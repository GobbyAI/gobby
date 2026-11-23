"""The landing freeze file vector: what ``write_freeze`` writes and ``read_freeze`` reads back.

``landing_freeze_vector.json`` sits beside the schema 3 cases as a declared non-case vector. Each
write row stores the freeze file the product writes for one set of arguments, parsed in key
order, and the state ``read_freeze`` returns for it; within each row ``set_at`` is ranked
(``ts_rank``) and the setting session is numbered (``uuid_ordinal``). Each read row stores the
state ``read_freeze`` returns for a missing file or for one raw file text. Everything is built
in one temporary directory. Each row has its own ``write-<n>`` or ``read-<n>`` path there,
passed where the product expects a git common directory and created only when the row writes a
file; no git repository is made. Running ``python -m tests.contracts.pilot_freeze_vector``
rewrites the committed file through the one writer.
"""

from __future__ import annotations

import json
import tempfile
from dataclasses import asdict
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from gobby.tasks.landing_policy import FREEZE_FILE_NAME, freeze_path, read_freeze, write_freeze
from tests.contracts import pilot_writer
from tests.contracts.corpus_v3 import V3_DIR
from tests.contracts.normalizers_v3 import Window, normalize_document
from tests.contracts.recorder_v3_redact import SecretRegistry

VECTOR_NAME = "landing_freeze_vector.json"
SESSION_ID = "5d1e0c6a-2b47-4f0e-9a3c-7e1f2d4b6a81"
TASK_ID = "7a0f3c51-1d2e-4b6a-8c90-5e1f2a3b4c99"
WRITES: tuple[dict[str, Any], ...] = (
    {"on": True, "reason": "synthetic freeze", "task_id": None},
    {"on": True, "reason": "synthetic bound freeze", "task_id": TASK_ID},
    {"on": False, "reason": "synthetic thaw", "task_id": None},
)
_VALID = {"on": True, "reason": "synthetic", "set_by_session_id": None, "set_at": None}
READS: tuple[tuple[str, str | None], ...] = (
    ("missing", None),
    ("not_json", "{"),
    ("not_an_object", "[]"),
    ("on_not_a_boolean", json.dumps({**_VALID, "on": "yes"})),
    ("reason_not_a_string", json.dumps({**_VALID, "reason": 1})),
    ("setter_not_a_string", json.dumps({**_VALID, "set_by_session_id": 1})),
    ("set_at_not_a_string", json.dumps({**_VALID, "set_at": 1})),
    ("task_not_a_string", json.dumps({**_VALID, "task_id": 1})),
    ("minimal", json.dumps(_VALID)),
)


class FreezeVectorError(ValueError):
    """The written freeze file is not the JSON text the vector describes."""


def _write_row(common: Path, arguments: dict[str, Any]) -> dict[str, Any]:
    """One write row, normalized on its own so its rank and ordinal never depend on another."""
    start = datetime.now(UTC)
    write_freeze(common, session_id=SESSION_ID, **arguments)
    text = freeze_path(common).read_text(encoding="utf-8")
    stored = json.loads(text)
    if text != json.dumps(stored, indent=2) + "\n":
        raise FreezeVectorError("the freeze file is not two-space JSON with a final newline")
    row = {"arguments": arguments, "file": stored, "read": asdict(read_freeze(common))}
    rules = {
        f"/{part}/{field}": rule
        for part in ("file", "read")
        for field, rule in (("set_at", "ts_rank"), ("set_by_session_id", "uuid_ordinal"))
    }
    window = Window(start=start, end=datetime.now(UTC))
    normalized: dict[str, Any] = normalize_document(row, rules, window=window)
    return normalized


def _read_row(common: Path, label: str, text: str | None) -> dict[str, Any]:
    if text is not None:
        target = freeze_path(common)
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")
    return {"label": label, "text": text, "read": asdict(read_freeze(common))}


def build_vector() -> dict[str, Any]:
    """Write and read every row in a temporary common directory; return the vector."""
    with tempfile.TemporaryDirectory(prefix="gobby_v3_freeze_") as scratch:
        root = Path(scratch)
        writes = [_write_row(root / f"write-{n}", a) for n, a in enumerate(WRITES)]
        reads = [_read_row(root / f"read-{n}", *row) for n, row in enumerate(READS)]
    return {
        "schema_version": 3,
        "description": (
            "The landing freeze file at <git-common-dir>/gobby/" + FREEZE_FILE_NAME + ": each write"
            " row is the file write_freeze stores (two-space JSON, keys in this order, a final"
            " newline) and the state read_freeze returns for it; each read row is the state"
            " read_freeze returns for a missing file or the given text."
        ),
        "path": "gobby/" + FREEZE_FILE_NAME,
        "writes": writes,
        "reads": reads,
    }


def write_vector(directory: Path = V3_DIR) -> Path:
    """Rewrite the committed vector through the one writer and return its path."""
    path = directory / VECTOR_NAME
    pilot_writer.write_committed(path, build_vector(), registry=SecretRegistry())
    return path


if __name__ == "__main__":
    write_vector()
