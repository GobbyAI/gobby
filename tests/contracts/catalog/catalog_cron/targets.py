"""Replay targets for the catalog_cron in-process cases.

A case names its target by a short name. ``schedule_targets`` answers the targets of
``schedules.json``: each builds a ``CronJob`` from the case's plain JSON fields and evaluates its
schedule under the case's fixed instant. ``service_targets`` answers the targets of
``services.json``: each runs one storage-layer scenario on the given hub database, owns the
rows it creates and answers plain JSON with generated ids and timestamps replaced by stable
labels. ``record_family`` takes one mapping, so a recording passes the union of both.
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

from gobby.storage.hub.protocol import HubDatabase


def schedule_targets() -> dict[str, Callable[..., Any]]:
    """The targets ``schedules.json`` names, keyed by target name."""
    raise NotImplementedError("the schedule targets are added by the recording commit")


def service_targets(db: HubDatabase) -> dict[str, Callable[..., Any]]:
    """The targets ``services.json`` names, each bound to ``db``, keyed by target name."""
    raise NotImplementedError("the service targets are added by the recording commit")
