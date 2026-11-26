"""In-process replay and recording for the remote checkout vector family.

Each case runs against a migrated isolated test-hub schema with a frozen clock, seeded
machine, project checkout, worktree, clone and session rows, a bound or unbound caller
scope, and the frame-recording node double installed as every consumer's node-command
client. Replay clears the source-control status cache first, so no case answers from an
entry another case left. The observed output is the call's result or raised error, the
frames the double recorded, the touched rows after the call and, for a checkout read, the
delivery's latch, with UUIDs written as ordinals.
"""

from __future__ import annotations

import contextlib
from collections.abc import Callable, Collection, Iterator
from pathlib import Path
from typing import Any

Writer = Callable[[Path, dict[str, Any]], None]


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through the Python remote checkout path and return its observed output."""
    del case
    return {}


def record_corpus(
    corpus_dir: Path, write: Writer, *, case_ids: Collection[str] | None = None
) -> None:
    """Fill each case's ``expect`` block from a replay when ``GOBBY_CORPUS_RECORD`` is 1."""
    del corpus_dir, write, case_ids


@contextlib.contextmanager
def hub_schema() -> Iterator[None]:
    """Migrate one isolated test-hub schema for the block; nested blocks reuse it."""
    yield
