"""Replay targets for the catalog_cron lifecycle cases in ``catalog_cron/lifecycle.json``.

Each case drives the cron scheduler or executor in process on the isolated test hub, with
doubles at the dispatch boundary. A target answers ``{"outcome": <answer>, "effects": [...]}``
where each effect is ``{"op": <name>, ...}`` with the JSON-safe arguments the double saw, in
call order (see ``tests/contracts/test_catalog_inproc_cron_lifecycle.py`` for the op names).
"""

from __future__ import annotations

from collections.abc import Callable
from typing import Any


def lifecycle_targets(db: Any) -> dict[str, Callable[..., Any]]:
    """The lifecycle replay targets bound to the test hub ``db``."""
    raise NotImplementedError("the catalog_cron lifecycle targets are not built yet")
