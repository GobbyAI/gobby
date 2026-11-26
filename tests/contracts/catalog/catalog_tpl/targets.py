"""Replay targets for the catalog_tpl in-process cases.

A case names its target by a short name. ``sync_targets`` answers the targets of ``sync.json``:
each builds a synthetic template tree in a temporary directory from the case's plain JSON
(relative path to file text), points the sync entry point under test at that tree, runs its own
first and, where the case says so, second sync on the given hub database, and answers the sync
result dict plus the registry rows the case reads, with generated ids and timestamps replaced
by stable labels. Each case starts from empty registry tables for the families it touches, so
no case depends on a case recorded before it.

``dryrun_targets`` answers the targets of ``dryrun.json`` (one synthetic definition through
the rule validation paths, the agent and pipeline dry runs, or the variables, MCP template and
prompt parsers) and ``generator.json`` (a synthetic tree through ``dryrun.generate``). They need
no database. ``record_family`` takes one mapping, so a recording passes the union of both.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from gobby.storage.hub.protocol import HubDatabase


def sync_targets(db: HubDatabase) -> dict[str, Callable[..., Any]]:
    """The targets ``sync.json`` names, each bound to ``db``, keyed by target name."""
    raise NotImplementedError("the sync targets are added by the recording commit")


def dryrun_targets() -> dict[str, Callable[..., Any]]:
    """The targets ``dryrun.json`` and ``generator.json`` name, keyed by target name."""
    raise NotImplementedError("the dry-run targets are added by the recording commit")
