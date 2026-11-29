"""The files seed: bytes, symlinks and modes written under the files home or the case checkout.

A case seeds a file no route can write for it, such as an attachment's bytes at its locator, a
USER.md that is not UTF-8, a symlink in its checkout or a file it cannot read, with one step:

```json
{"files": {"root": "files_home", "entries": [
  {"path": "USER.md", "text": "..."},
  {"path": "pixel.png", "base64": "..."},
  {"path": "link.txt", "symlink": "target.txt"},
  {"path": "locked.txt", "text": "...", "mode": "000"}
]}}
```

``root`` is ``files_home`` (the run home's ``files`` directory) or ``checkout`` (the case's
seeded checkout). Each entry holds exactly one of ``text``, ``base64`` or ``symlink`` and an
optional octal ``mode``. Entries are written in order, after the case's other per-case seeds.
A path is relative and stays under its root; a symlink's target stays under the run root. A
text or base64 entry never writes through a symlink already at its path, from any step.
"""

from __future__ import annotations

import base64
import binascii
import errno
import os
import re
from collections.abc import Mapping
from pathlib import Path, PurePosixPath
from typing import Any

FILES_SEED_KIND = "files"
FILES_ROOTS = ("files_home", "checkout")
ENTRY_PAYLOADS = ("text", "base64", "symlink")
STEP_KEYS = frozenset({"root", "entries"})
ENTRY_KEYS = frozenset({"path", "mode", *ENTRY_PAYLOADS})
_MODE = re.compile(r"[0-7]{3,4}")


class FilesSeedError(ValueError):
    """A files seed step is malformed or would write outside its root."""


def apply_files_seed(
    step: Mapping[str, Any],
    *,
    files_home: Path,
    checkout: Path | None,
    run_root: Path,
    case_name: str,
) -> list[str]:
    """Write the step's entries under its root and return their relative paths, in order.

    Every entry is checked before the first is written, so a refused step writes nothing.
    """
    if not isinstance(step, Mapping) or set(step) != STEP_KEYS:
        raise FilesSeedError(f"{case_name}: a files seed holds exactly root and entries")
    root_name = step["root"]
    if root_name not in FILES_ROOTS:
        raise FilesSeedError(f"{case_name}: files seed root {root_name!r} is not {FILES_ROOTS}")
    root = files_home if root_name == "files_home" else checkout
    if root is None:
        raise FilesSeedError(f"{case_name}: a checkout files seed needs a seeded checkout")
    entries = step["entries"]
    if not isinstance(entries, list) or not entries:
        raise FilesSeedError(f"{case_name}: a files seed lists at least one entry")
    planned = [_plan(entry, root=root, run_root=run_root, case_name=case_name) for entry in entries]
    _refuse_entries_under_links(planned, case_name=case_name)
    written: list[str] = []
    for relative, target, entry in planned:
        _write(target, entry, root=root, case_name=case_name)
        written.append(relative)
    return written


def _plan(
    entry: Any, *, root: Path, run_root: Path, case_name: str
) -> tuple[str, Path, Mapping[str, Any]]:
    """Check one entry's shape and place."""
    if not isinstance(entry, Mapping) or not set(entry) <= ENTRY_KEYS or "path" not in entry:
        raise FilesSeedError(f"{case_name}: a files seed entry holds path, one payload and mode")
    payloads = [key for key in ENTRY_PAYLOADS if key in entry]
    if len(payloads) != 1:
        raise FilesSeedError(f"{case_name}: a files seed entry holds one payload, not {payloads}")
    relative = entry["path"]
    if not isinstance(relative, str) or not relative:
        raise FilesSeedError(f"{case_name}: a files seed path is a non-empty string")
    if PurePosixPath(relative).is_absolute() or ".." in PurePosixPath(relative).parts:
        raise FilesSeedError(f"{case_name}: files seed path {relative!r} leaves its root")
    target = root / relative
    if not _inside(target.parent, root):
        raise FilesSeedError(f"{case_name}: files seed path {relative!r} leaves its root")
    if "symlink" not in entry and target.is_symlink():
        raise FilesSeedError(f"{case_name}: files seed path {relative!r} is an existing symlink")
    mode = entry.get("mode")
    if "mode" in entry and (not isinstance(mode, str) or _MODE.fullmatch(mode) is None):
        raise FilesSeedError(f"{case_name}: files seed mode {mode!r} is not octal")
    if "mode" in entry and "symlink" in entry:
        # A mode change follows the link, so it would change the link's target instead.
        raise FilesSeedError(f"{case_name}: a files seed symlink takes no mode")
    if "text" in entry and not isinstance(entry["text"], str):
        raise FilesSeedError(f"{case_name}: files seed text is a string")
    if "base64" in entry:
        try:
            base64.b64decode(str(entry["base64"]), validate=True)
        except (binascii.Error, ValueError) as error:
            raise FilesSeedError(f"{case_name}: files seed base64 does not decode") from error
    if "symlink" in entry:
        link = entry["symlink"]
        if not isinstance(link, str) or not link:
            raise FilesSeedError(f"{case_name}: a files seed symlink target is a string")
        if not _inside(target.parent / link, run_root):
            raise FilesSeedError(f"{case_name}: files seed symlink {link!r} leaves the run root")
    return relative, target, entry


def _refuse_entries_under_links(
    planned: list[tuple[str, Path, Mapping[str, Any]]], *, case_name: str
) -> None:
    """Refuse an entry at or beneath a symlink entry of the same step, in any order.

    Paths compare case-folded, so a case variant of the link's path is refused on every
    filesystem, a case-insensitive one included.
    """

    def folded(relative: str) -> tuple[str, ...]:
        return tuple(part.casefold() for part in PurePosixPath(relative).parts)

    links = [
        (index, folded(relative))
        for index, (relative, _, entry) in enumerate(planned)
        if "symlink" in entry
    ]
    for index, (relative, _target, _entry) in enumerate(planned):
        parts = folded(relative)
        if any(other != index and parts[: len(link)] == link for other, link in links):
            raise FilesSeedError(
                f"{case_name}: files seed path {relative!r} lies at or under a symlink entry"
            )


def _inside(path: Path, root: Path) -> bool:
    """Whether ``path`` resolves under ``root``; a missing tail resolves as it is spelled."""
    return Path(os.path.realpath(path)).is_relative_to(os.path.realpath(root))


def _write(target: Path, entry: Mapping[str, Any], *, root: Path, case_name: str) -> None:
    target.parent.mkdir(parents=True, exist_ok=True)
    # An earlier entry's symlinked directory could carry a later path out of its root.
    if not _inside(target.parent, root):
        raise FilesSeedError(f"{case_name}: files seed path {entry['path']!r} leaves its root")
    if "symlink" in entry:
        os.symlink(str(entry["symlink"]), target)
        return
    if "text" in entry:
        data = str(entry["text"]).encode("utf-8")
    else:
        data = base64.b64decode(str(entry["base64"]), validate=True)
    # O_NOFOLLOW refuses a final symlink at write time, and the mode goes to the opened file,
    # so neither the bytes nor the mode can reach a link's target.
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW
    try:
        # 0o666 under the umask is the mode write_bytes gave an entry without its own mode.
        fd = os.open(target, flags, 0o666)
    except OSError as error:
        if error.errno != errno.ELOOP:
            raise
        raise FilesSeedError(
            f"{case_name}: files seed path {entry['path']!r} is an existing symlink"
        ) from error
    with os.fdopen(fd, "wb") as handle:
        handle.write(data)
        if "mode" in entry:
            os.fchmod(handle.fileno(), int(str(entry["mode"]), 8))
