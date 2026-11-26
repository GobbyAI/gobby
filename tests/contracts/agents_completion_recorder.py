"""In-process replay and recording for the agents completion vector family.

Each case runs against a migrated isolated test-hub schema with a frozen clock, the process
globals reset (the terminal delivery admission, offload and in-flight maps among them), a fresh
completion registry and doubled wake and credential collaborators. The observed output is the
call's result or raised error, the collaborator call log, the completion registry's state and
the rows of the touched tables after the call, with UUIDs written as ordinals.
"""

from __future__ import annotations

import contextlib
from collections.abc import Callable, Collection, Iterator
from pathlib import Path
from typing import Any

Writer = Callable[[Path, dict[str, Any]], None]


def replay_case(case: dict[str, Any]) -> dict[str, Any]:
    """Run one case through the Python completion path and return its observed output."""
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
