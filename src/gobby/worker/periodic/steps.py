"""The worker's periodic group table, aggregated from the group modules."""

from __future__ import annotations

from gobby.worker.periodic import (
    agents,
    automation,
    cron,
    families,
    isolation,
    maintenance,
    messaging,
    sessions,
)
from gobby.worker.periodic.runtime import GroupDef

_MODULES = (maintenance, messaging, isolation, sessions, agents, cron, automation, families)


def build_groups(owner: object) -> tuple[GroupDef, ...]:
    """Every periodic group the worker serves, bound to ``owner``'s long-lived instances."""
    return tuple(definition for module in _MODULES for definition in module.groups(owner))
