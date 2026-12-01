"""Periodic groups of the agent lifecycle monitor loop. The table is empty until it is ported."""

from __future__ import annotations

from gobby.worker.periodic.runtime import GroupDef


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances."""
    return ()
