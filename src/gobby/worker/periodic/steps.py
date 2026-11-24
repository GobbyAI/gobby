"""The worker's periodic group table, aggregated from the group modules (R4-4, R4-21)."""

from __future__ import annotations

from gobby.worker.periodic.runtime import GroupDef


def build_groups(owner: object) -> tuple[GroupDef, ...]:
    """Every periodic group the worker serves, bound to ``owner``'s long-lived instances."""
    return ()
