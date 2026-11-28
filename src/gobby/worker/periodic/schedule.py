"""First-run rules and segment plans for the periodic groups.

A group's first run follows its Python loop's rule: at once, after a fixed delay, or after the
deterministic maintenance startup offset. A group's segment plan splits its ordered steps at
each bound native step: a segment is a maximal run of Python steps, or one native step.
"""

from __future__ import annotations

from collections.abc import Collection, Sequence
from dataclasses import dataclass
from typing import Literal

from gobby.runner_maintenance_recurring import (
    _MAINTENANCE_STARTUP_WINDOW_SECONDS,
    _deterministic_startup_delay,
)

STARTUP_WINDOW_SECONDS = _MAINTENANCE_STARTUP_WINDOW_SECONDS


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
    match rule:
        case Immediate():
            return 0
        case FixedDelay(delay_ms=delay_ms):
            return delay_ms
        case StartupOffset(name=name, window_seconds=window_seconds):
            # The maintenance loops' own rule, so the offset equals the Python runner's.
            seconds = _deterministic_startup_delay(name, window_seconds=window_seconds)
            return round(seconds * 1000)


@dataclass(frozen=True, slots=True)
class PlanSegment:
    """One segment of a group's plan: its index, its kind and the steps it runs."""

    segment: int
    kind: Literal["python", "native"]
    steps: tuple[str, ...]

    def to_json(self) -> dict[str, object]:
        """The wire form ``periodic.schedule`` returns for this segment.

        A native segment names its one step, which the driver runs itself.
        """
        wire: dict[str, object] = {"segment": self.segment, "kind": self.kind}
        if self.kind == "native":
            wire["step"] = self.steps[0]
        return wire


def segment_plan(steps: Sequence[str], bound_natives: Collection[str]) -> tuple[PlanSegment, ...]:
    """Split ``steps`` into segments, giving each step named in ``bound_natives`` its own.

    A bound native that names no step of the group leaves the plan unchanged.
    """
    plan: list[PlanSegment] = []
    run: list[str] = []

    def close_run() -> None:
        if run:
            plan.append(PlanSegment(segment=len(plan), kind="python", steps=tuple(run)))
            run.clear()

    for name in steps:
        if name in bound_natives:
            close_run()
            plan.append(PlanSegment(segment=len(plan), kind="native", steps=(name,)))
        else:
            run.append(name)
    close_run()
    return tuple(plan)
