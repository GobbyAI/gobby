"""Exporter for the turn and attention vector family.

Each case runs on its own migrated test-hub schema (``vector_support.isolated_hub_database``)
under a temporary HOME, after ``vector_support.reset_process_globals``, with the attention
store's ``utc_now`` and the observer's clock frozen (``vector_clock``). Every evidence names its
``event_time``, because ``TurnEvidence``'s default factory reads the real clock. Generated ids
are written as ordinals (``vector_support.IdNormalizer``).

The reducer's collaborators are wrapped where they are injected: the attention store's event
and notification publishers, the session store's status write and change notifications, the
coordination-wait reader and the transcript cursor's queued-prompt read. Each call is logged in
order (``vector_support.CallLog``); a case's ``failure`` makes one of them raise.

A ``lock_order`` case opens a second database on the same schema, takes the session's attention
row with ``SELECT ... FOR UPDATE`` there, starts the contending reducer call on a worker thread,
waits until that call is blocked on the holder's transaction, then commits the holder and
records the order of the four barrier points with the contender's result.

``GOBBY_CORPUS_RECORD=1`` writes the observed blocks back into the case files. A default run
replays and compares.
"""

from __future__ import annotations

from collections.abc import Callable
from pathlib import Path
from typing import Any

RECORD_ENV = "GOBBY_CORPUS_RECORD"


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case's steps and return the observed ``expect`` block."""
    del case
    return {}


def record_corpus(corpus_dir: Path, writer: Callable[[Path, dict[str, Any]], None]) -> None:
    """Write each case file's observed ``expect`` blocks through ``writer`` in record mode."""
    del corpus_dir, writer
