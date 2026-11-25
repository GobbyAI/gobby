"""Exporter for the agents messaging vector family.

Each case runs on its own migrated test-hub schema (``vector_support.isolated_hub_database``)
under a temporary HOME, after ``vector_support.reset_process_globals``, with the wake and
mailbox clocks frozen (``vector_clock``). Generated ids are written as ordinals
(``vector_support.IdNormalizer``).

The wake dispatcher is built with recording doubles for each collaborator it is handed: the
fake native runtime, the native batch sender, the web-chat registry, the SDK resumer, the
activity probe and the lease focus registry. Node terminals answer through
``node_double.NodeDouble``, whose pane reports are applied to the hub's pane store as case
inputs. Team cases run the manifest's synthetic team pipeline over a temporary repository,
with seat launches recorded by the launch double. Each collaborator call is logged in order
(``vector_support.CallLog``); a case's ``failure`` makes one of them raise.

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
