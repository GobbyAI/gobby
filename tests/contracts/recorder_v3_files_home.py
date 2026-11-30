"""Startup files under a recording daemon's files home.

A family whose cases read or remove bytes the daemon keeps under its files home declares a
``files_home_files`` startup key: an object that maps a relative POSIX path to its text. Before
the daemon starts, ``write_files_home_files`` writes each file under the run home's ``files``
root, the files home the daemon's bootstrap names, so a case's ``files_home_write`` capture sees
the bytes in its before-snapshot. Every path is checked before any file is written: an absolute
path, a ``..`` or empty segment, a backslash, or a value that is not text is refused.
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path, PurePosixPath
from typing import Any

from tests.contracts.recorder_v3_captures import FILES_ROOT

FILES_HOME_FILES_KEY = "files_home_files"


class FilesHomeStartupError(ValueError):
    """The ``files_home_files`` block is malformed or names a path outside the files home."""


def checked_files(block: Any) -> dict[str, str]:
    """The block's files by relative path; refuse the whole block on its first bad entry."""
    if not isinstance(block, Mapping) or not block:
        raise FilesHomeStartupError(f"{FILES_HOME_FILES_KEY} maps relative paths to text")
    checked: dict[str, str] = {}
    for name, text in block.items():
        relative = isinstance(name, str) and bool(name) and "\\" not in name
        parts = name.split("/") if relative else []
        if (
            not relative
            or PurePosixPath(name).is_absolute()
            or any(part in ("", ".", "..") for part in parts)
            or not isinstance(text, str)
        ):
            raise FilesHomeStartupError(f"{name!r} is not a relative files home path with text")
        checked[name] = text
    return checked


def write_files_home_files(block: Any, *, home: Path) -> list[Path]:
    """Write the block's files under ``home``'s files root; return the written paths."""
    files = checked_files(block)
    root = (home / FILES_ROOT).resolve()
    written: list[Path] = []
    for name, text in sorted(files.items()):
        target = root.joinpath(*name.split("/"))
        target.parent.mkdir(parents=True, exist_ok=True)
        if not target.parent.resolve().is_relative_to(root):
            raise FilesHomeStartupError(f"{name!r} resolves outside the files home")
        target.write_text(text, encoding="utf-8")
        written.append(target)
    return written
