"""Synthetic template trees and the stable labels the catalog_tpl targets record.

``synthetic_tree`` writes a case's plain JSON tree (install-relative path to file text) into a
temporary install directory and points ``get_install_dir`` at it for the block, so every sync
entry point and its ``get_bundled_*_path`` helper reads that tree. ``Labeller`` turns what a
run answers into committed JSON: the tree's location becomes ``<tree>``, a UUID becomes a
label numbered in first-seen order (the global project and the case project keep fixed
labels), a timestamp becomes ``<ts>`` and pydantic's versioned help links are dropped.
"""

from __future__ import annotations

import os
import re
import tempfile
import uuid
from collections.abc import Iterable, Iterator, Mapping
from contextlib import ExitStack, contextmanager
from datetime import date, datetime
from pathlib import Path
from typing import Any
from unittest.mock import patch

from gobby.storage.projects import GLOBAL_PROJECT_ID

TREE_LABEL = "<tree>"
CASE_PROJECT_ID = "7f3c0b6e-1d2a-4c55-9e10-00000000c7a1"
CASE_PROJECT_LABEL = "<project>"
INSTALL_DIR_NAMES = (
    "gobby.paths.get_install_dir",
    "gobby.agents.detection.registry.get_install_dir",
)
UUID_TEXT = re.compile(r"\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
ISO_TIME = re.compile(r"^\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}")
PYDANTIC_LINK = re.compile(r"\n? *For further information visit https://errors\.pydantic\.dev/\S+")


def confined(root: Path, relatives: Iterable[str]) -> list[Path]:
    """``root / relative`` for each path, refused unless every one resolves strictly beneath it.

    Every path is checked before the caller touches any, so a refusal writes, removes and
    chmods nothing. Both sides resolve, so ``..``, an absolute path and a symlink inside the
    root that leads outside it are all refused, and a symlinked temporary root is not.
    """
    base = Path(os.path.realpath(root))
    targets: list[Path] = []
    for relative in relatives:
        target = root / relative
        resolved = Path(os.path.realpath(target))
        if resolved == base or not resolved.is_relative_to(base):
            raise ValueError(f"fixture path {relative!r} lies outside the fixture root")
        targets.append(target)
    return targets


def write_tree(root: Path, files: Mapping[str, str | None]) -> None:
    """Write each install-relative file under ``root``; a ``None`` text removes the file."""
    for path, text in zip(confined(root, files), files.values(), strict=True):
        if text is None:
            if path.exists():
                path.unlink()
            continue
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")


def make_unreadable(root: Path, relatives: Iterable[str]) -> None:
    """Clear the mode of each install-relative path under ``root``."""
    for path in confined(root, relatives):
        os.chmod(path, 0)


@contextmanager
def synthetic_tree(files: Mapping[str, str | None]) -> Iterator[Path]:
    """A temporary install directory holding ``files``, served by ``get_install_dir``."""
    with tempfile.TemporaryDirectory(prefix="catalog-tpl-") as scratch:
        root = Path(scratch) / "install"
        root.mkdir()
        write_tree(root, files)
        try:
            with ExitStack() as stack:
                for name in INSTALL_DIR_NAMES:
                    stack.enter_context(patch(name, return_value=root))
                yield root
        finally:
            for path in root.rglob("*"):
                if not path.is_symlink():
                    os.chmod(path, 0o755 if path.is_dir() else 0o644)


class Labeller:
    """Stable labels for one case's answers; labels are shared across the whole case."""

    def __init__(self, root: Path) -> None:
        self.roots = sorted({str(root), str(root.resolve())}, key=len, reverse=True)
        self.ids: dict[str, str] = {
            GLOBAL_PROJECT_ID: "<global>",
            CASE_PROJECT_ID: CASE_PROJECT_LABEL,
        }

    def _id(self, text: str) -> str:
        if text not in self.ids:
            self.ids[text] = f"<id:{len(self.ids) - 1}>"
        return self.ids[text]

    def text(self, value: str) -> str:
        for root in self.roots:
            value = value.replace(root, TREE_LABEL)
        value = PYDANTIC_LINK.sub("", value)
        if UUID_TEXT.fullmatch(value):
            return self._id(value)
        if ISO_TIME.match(value):
            return "<ts>"
        return UUID_TEXT.sub(lambda match: self._id(match.group(0)), value)

    def __call__(self, value: Any) -> Any:
        if isinstance(value, datetime | date):
            return "<ts>"
        if isinstance(value, uuid.UUID):
            return self._id(str(value))
        if isinstance(value, str):
            return self.text(value)
        if isinstance(value, Path):
            return self.text(str(value))
        if isinstance(value, Mapping):
            return {self.text(str(key)): self(item) for key, item in value.items()}
        if isinstance(value, list | tuple | set | frozenset):
            items = [self(item) for item in value]
            return sorted(items, key=repr) if isinstance(value, set | frozenset) else items
        return value
