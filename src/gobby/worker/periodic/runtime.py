"""The per-generation attempt runner behind ``periodic.schedule``, ``start`` and ``poll``.

One ``AttemptRunner`` serves one worker generation. Its state per group is the current attempt
(``<generation>:<group>:<seq>``), the next Python segment, the running segment and the
retained result of the last finished one. ``start`` begins a segment's task and answers
``started`` with the worker's own start wait; it never awaits the segment's body, because the
worker channel serves one frame at a time. ``poll`` answers ``running`` or the retained
``finished``; the result is retained until the group starts another segment. A stale or
out-of-order call is answered with a ``refused`` result rather than an exception, because an
op exception is ``OpFailed`` and retires the worker. A step's exception is captured as
``finished`` with ``ok`` false.

Every reply is a JSON object whose ``*_ms`` fields are whole integers, as the Rust driver
reads them with ``as_u64``.
"""

from __future__ import annotations

import time
from collections.abc import Awaitable, Callable, Sequence
from dataclasses import dataclass

from gobby.worker.periodic.schedule import FirstRun

ERROR_CAP = 2048

Clock = Callable[[], float]
Reply = dict[str, object]


@dataclass(frozen=True, slots=True)
class StepContext:
    """What one step body sees: its group, its attempt and the attempt's config capture."""

    group: str
    attempt: str
    capture: object


StepBody = Callable[[StepContext], Awaitable[None]]


@dataclass(frozen=True, slots=True)
class StepDef:
    """One loop step. ``skip_rest_on_error`` ends the iteration when the step fails."""

    name: str
    body: StepBody
    skip_rest_on_error: bool = False


@dataclass(frozen=True, slots=True)
class GroupDef:
    """One periodic group: its ordered steps, first-run rule and per-attempt config capture.

    ``capture`` runs once per attempt, at the start of its first segment. ``next_delay_ms``
    reads the sleep after an iteration from that capture.
    """

    name: str
    steps: tuple[StepDef, ...]
    first_run: FirstRun
    capture: Callable[[], Awaitable[object]]
    next_delay_ms: Callable[[object], int]


class AttemptRunner:
    """The attempt state of every group for one worker generation."""

    def __init__(
        self,
        generation: int,
        groups: Sequence[GroupDef],
        *,
        clock: Clock = time.monotonic,
    ) -> None:
        self.generation = generation
        self._groups = tuple(groups)
        self._clock = clock

    def schedule(self, bound_natives: Sequence[str]) -> Reply:
        """Each group's first run and segment plan for this generation."""
        return {}

    async def start(self, group: str, attempt: str, segment: int, deadline_ms: int | None) -> Reply:
        """Start ``segment`` of ``attempt`` under the remaining budget ``deadline_ms``."""
        return {}

    def poll(self, group: str, attempt: str, segment: int) -> Reply:
        """The state of ``segment`` of ``attempt``: running, or its retained result."""
        return {}

    async def close(self) -> None:
        """Cancel every running segment task and wait for it to end."""


async def periodic_schedule(*, generation: int, bound_natives: tuple[str, ...]) -> Reply:
    """The ``periodic.schedule`` op: build this generation's runner and return its plans."""
    return {}


async def periodic_start(
    *, group: str, attempt: str, segment: int, deadline_ms: int | None
) -> Reply:
    """The ``periodic.start`` op on the current generation's runner."""
    return {}


async def periodic_poll(*, group: str, attempt: str, segment: int) -> Reply:
    """The ``periodic.poll`` op on the current generation's runner."""
    return {}
