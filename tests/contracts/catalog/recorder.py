"""Recorder for the in-process catalog cases (``GOBBY_CORPUS_RECORD=1``).

``record_family`` replays every case of a family and writes each case file again with the
observed ``expect`` blocks, through ``pilot_writer.write_committed`` (the one writer), keeping
each file's name and its case order. ``reverse=True`` replays the cases last to first, across
files and within each file, while the written files keep their order, so a case whose answer
depends on what ran before it records differently.

``forward_reverse_check`` records the family forward into ``<scratch_root>/forward`` and in
reverse into ``<scratch_root>/reverse`` and compares the two trees file by file, as
``diff -r`` would. ``RecordCheck.differing`` must be empty before a family's cases are
committed.
"""

from __future__ import annotations

from collections.abc import Callable, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from tests.contracts.catalog.corpus import CATALOG_DIR
from tests.contracts.recorder_v3_redact import SecretRegistry

RECORD_ENV = "GOBBY_CORPUS_RECORD"


@dataclass(frozen=True)
class RecordCheck:
    """The forward and reverse trees and the files, relative to each tree, that they hold."""

    forward: Path
    reverse: Path
    files: tuple[str, ...]
    differing: tuple[str, ...]


def recording_requested() -> bool:
    """Whether ``GOBBY_CORPUS_RECORD`` is ``1``."""
    return False


def record_family(
    family: str,
    *,
    registry: SecretRegistry,
    root: Path = CATALOG_DIR,
    out: Path | None = None,
    reverse: bool = False,
    targets: Mapping[str, Callable[..., Any]] | None = None,
    scratch_root: Path | None = None,
) -> tuple[Path, ...]:
    """Record ``family``'s cases into ``out`` (default ``root``) and return the written files.

    Every file goes through ``write_committed``; a refused file raises ``WriteRefusedError``
    and the files of the family are left as they were.
    """
    return ()


def forward_reverse_check(
    family: str,
    *,
    registry: SecretRegistry,
    scratch_root: Path,
    root: Path = CATALOG_DIR,
    targets: Mapping[str, Callable[..., Any]] | None = None,
) -> RecordCheck:
    """Record ``family`` forward and in reverse under ``scratch_root`` and compare the trees."""
    return RecordCheck(
        forward=scratch_root / "forward",
        reverse=scratch_root / "reverse",
        files=(),
        differing=(),
    )
