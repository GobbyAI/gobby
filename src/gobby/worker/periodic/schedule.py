"""First-run rules and segment plans for the periodic groups (R4-21, R4-45).

A group's first run follows its Python loop's rule: at once, after a fixed delay, or after the
deterministic maintenance startup offset. A group's segment plan splits its ordered steps at
each bound native step: a segment is a maximal run of Python steps, or one native step.
"""

from __future__ import annotations

from collections.abc import Collection, Sequence
from dataclasses import dataclass
from typing import Literal

STARTUP_WINDOW_SECONDS = 300


@dataclass(frozen=True, slots=True)
class Immediate:
    """The loop runs its first iteration at once."""


@dataclass(frozen=True, slots=True)
class FixedDelay:
    """The loop sleeps a fixed time before its first iteration."""

    delay_ms: int


@dataclass(frozen=True, slots=True)
class StartupOffset:
    """The maintenance loops' deterministic offset in ``[1, window_seconds]`` seconds."""

    name: str
    window_seconds: int = STARTUP_WINDOW_SECONDS


FirstRun = Immediate | FixedDelay | StartupOffset


def first_run_ms(rule: FirstRun) -> int:
    """The first run of ``rule``, in whole milliseconds."""
    return -1


@dataclass(frozen=True, slots=True)
class PlanSegment:
    """One segment of a group's plan: its index, its kind and the steps it runs."""

    segment: int
    kind: Literal["python", "native"]
    steps: tuple[str, ...]

    def to_json(self) -> dict[str, object]:
        """The wire form ``periodic.schedule`` returns for this segment."""
        return {}


def segment_plan(steps: Sequence[str], bound_natives: Collection[str]) -> tuple[PlanSegment, ...]:
    """Split ``steps`` into segments, giving each step named in ``bound_natives`` its own."""
    return ()
