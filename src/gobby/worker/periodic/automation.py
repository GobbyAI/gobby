"""Periodic groups of the system automation tick loop.

The group's shape follows the loop list: one iteration is the stale-claim sweep, then pipeline
maintenance. The step bodies are not ported yet and do nothing.
"""

from __future__ import annotations

from gobby.worker.periodic.runtime import GroupDef, StepContext, StepDef
from gobby.worker.periodic.schedule import Immediate

GROUP = "system-automation"


async def _not_ported(context: StepContext) -> None:
    """A step whose body is not ported yet."""


async def _no_capture() -> object:
    return None


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances."""
    return (
        GroupDef(
            name=GROUP,
            steps=(
                StepDef(name="stale-claim-sweep", body=_not_ported, skip_rest_on_error=True),
                StepDef(name="pipeline-maintenance", body=_not_ported, skip_rest_on_error=True),
            ),
            first_run=Immediate(),
            capture=_no_capture,
            next_delay_ms=lambda captured: 0,
        ),
    )
