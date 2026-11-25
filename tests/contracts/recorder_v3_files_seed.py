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
A path is relative and stays under its root; a symlink's target stays under the run root.
"""

from __future__ import annotations

from collections.abc import Mapping
from pathlib import Path
from typing import Any

FILES_SEED_KIND = "files"
FILES_ROOTS = ("files_home", "checkout")
ENTRY_PAYLOADS = ("text", "base64", "symlink")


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
    """Write the step's entries under its root and return their relative paths, in order."""
    return []
