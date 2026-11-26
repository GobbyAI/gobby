"""The worker's periodic group table, aggregated from the group modules."""

from __future__ import annotations

from gobby.worker.periodic.runtime import GroupDef


def build_groups(owner: object) -> tuple[GroupDef, ...]:
    """Every periodic group the worker serves, bound to ``owner``'s long-lived instances."""
    return ()
