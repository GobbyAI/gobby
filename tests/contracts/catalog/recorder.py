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

import os
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from tests.contracts import pilot_writer
from tests.contracts.catalog.corpus import CATALOG_DIR, CorpusError, load_family_files, replay_case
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
    return os.environ.get(RECORD_ENV) == "1"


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
    files = load_family_files(family, root)
    order = [
        (file_index, case_index)
        for file_index, (_, document) in enumerate(files)
        for case_index in range(len(document["cases"]))
    ]
    if reverse:
        order.reverse()
    observed: dict[tuple[int, int], dict[str, Any]] = {}
    for file_index, case_index in order:
        case = files[file_index][1]["cases"][case_index]
        observed[(file_index, case_index)] = replay_case(case, targets=targets)
    destination = root if out is None else out
    payloads: list[tuple[Path, dict[str, Any]]] = []
    for file_index, (path, document) in enumerate(files):
        cases = []
        for case_index, case in enumerate(document["cases"]):
            kept = {key: value for key, value in case.items() if key != "expect"}
            cases.append({**kept, "expect": observed[(file_index, case_index)]})
        payloads.append((destination / family / path.name, {**document, "cases": cases}))
    refused: list[str] = []
    for path, payload in payloads:
        misplaced = pilot_writer.target_refusal(path, scratch_root=scratch_root)
        if misplaced is not None:
            refused.append(misplaced)
            continue
        refused.extend(pilot_writer.refusals(path, payload, registry=registry))
    if refused:
        raise pilot_writer.WriteRefusedError("; ".join(refused))
    for path, payload in payloads:
        pilot_writer.write_committed(path, payload, registry=registry, scratch_root=scratch_root)
    return tuple(path for path, _ in payloads)


def _tree_files(tree: Path) -> dict[str, bytes]:
    if not tree.is_dir():
        return {}
    return {
        path.relative_to(tree).as_posix(): path.read_bytes()
        for path in sorted(tree.rglob("*"))
        if path.is_file()
    }


def forward_reverse_check(
    family: str,
    *,
    registry: SecretRegistry,
    scratch_root: Path,
    root: Path = CATALOG_DIR,
    targets: Mapping[str, Callable[..., Any]] | None = None,
) -> RecordCheck:
    """Record ``family`` forward and in reverse under ``scratch_root`` and compare the trees."""
    forward = scratch_root / "forward"
    reverse = scratch_root / "reverse"
    for tree in (forward, reverse):
        if _tree_files(tree):
            raise CorpusError(f"{tree} already holds a recording; compare into empty trees")
    for tree, backwards in ((forward, False), (reverse, True)):
        record_family(
            family,
            registry=registry,
            root=root,
            out=tree,
            reverse=backwards,
            targets=targets,
            scratch_root=scratch_root,
        )
    forward_files = _tree_files(forward)
    reverse_files = _tree_files(reverse)
    files = tuple(sorted(forward_files.keys() | reverse_files.keys()))
    differing = tuple(name for name in files if forward_files.get(name) != reverse_files.get(name))
    return RecordCheck(forward=forward, reverse=reverse, files=files, differing=differing)
