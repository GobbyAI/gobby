"""Periodic groups of the session lifecycle loops.

The groups and their steps are named as the loop list names them; the step bodies are not
ported yet, so each one does nothing.
"""

from __future__ import annotations

from gobby.worker.periodic.runtime import GroupDef, StepContext, StepDef
from gobby.worker.periodic.schedule import Immediate

EXPIRE_STEPS = (
    "idle-inactive-sessions",
    "expire-orphaned-handoffs",
    "compact-workflow-prune",
    "expired-session-state",
    "expire-stale-sessions",
    "retire-hook-effects",
    "prune-startup-marks",
    "prune-thread-hosts",
    "expire-empty-sessions",
    "prune-empty-sessions",
    "soft-deleted-definition-purge",
    "dream-hidden-purge",
    "dream-run-history-prune",
    "prompt-file-cleanup",
)
PROCESS_STEPS = ("transcript-processing",)
KG_STEPS = ("graph-queue",)

_DEFAULT_DELAY_MS = {
    "session-expire": 3_600_000,
    "session-process": 300_000,
    "session-kg": 1_800_000,
}


async def _not_ported(context: StepContext) -> None:
    """A step whose body is not ported yet."""
    return None


async def _no_capture() -> object:
    return None


def _group(name: str, steps: tuple[str, ...]) -> GroupDef:
    delay_ms = _DEFAULT_DELAY_MS[name]
    return GroupDef(
        name=name,
        steps=tuple(StepDef(name=step, body=_not_ported) for step in steps),
        first_run=Immediate(),
        capture=_no_capture,
        next_delay_ms=lambda captured: delay_ms,
    )


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances."""
    return (
        _group("session-expire", EXPIRE_STEPS),
        _group("session-process", PROCESS_STEPS),
        _group("session-kg", KG_STEPS),
    )
