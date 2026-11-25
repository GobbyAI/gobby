"""Periodic groups of the hook inbox and message cleanup loops, empty until they are ported."""

from __future__ import annotations

from gobby.worker.periodic.runtime import GroupDef


def groups(owner: object) -> tuple[GroupDef, ...]:
    """This module's groups, bound to ``owner``'s long-lived instances."""
    return ()
