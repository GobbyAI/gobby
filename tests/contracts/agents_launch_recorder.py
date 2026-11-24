"""In-process replay and recording for the agents launch vector family.

Each case runs inside ``agents_launcher.fake_launcher`` (the no-subprocess guard, a
``FakeRuntime`` bound to every ``SpawnRequest``, the SRT preflight as a logged no-op and a
scripted ``shutil.which``), with ``node_double.NodeDouble`` installed for node commands, a
frozen clock, a migrated isolated test-hub schema and the process globals reset. The observed
output is the call's result, the node frames sent, the collaborator call log, the fake
runtime's launch record and the row deltas, with UUIDs written as ordinals.
"""

from __future__ import annotations

from collections.abc import Callable
from pathlib import Path
from typing import Any


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through the Python launch path and return its observed output."""
    del case
    return {}


def record_corpus(corpus_dir: Path, write: Callable[[Path, dict[str, Any]], None]) -> None:
    """Fill each case's ``expect`` block from a replay when ``GOBBY_CORPUS_RECORD`` is 1."""
    del corpus_dir, write
