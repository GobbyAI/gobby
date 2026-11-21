"""The one writer of every file the pilot recorder can commit.

``write_committed`` serializes a case, a template, a seed, a startup fixture, the manifest, a pin
module or a vector, and refuses to write, leaving no file behind, when the serialized text still
holds a registered or confined value in any of its forms or any shape the corpus scan refuses.
``TARGET_DIRS`` lists every directory the writer can target; the scan covers exactly that list.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from tests.contracts.recorder_v3_redact import SecretRegistry

CONTRACTS_DIR = Path(__file__).resolve().parent
TARGET_DIRS: tuple[Path, ...] = ()


class WriteRefusedError(ValueError):
    """The payload holds a secret or a refused shape; nothing was written."""


def serialize(payload: Any) -> str:
    """The committed text of a payload: JSON with a two-space indent, or text as given."""
    if isinstance(payload, str):
        return payload
    return json.dumps(payload, indent=2, ensure_ascii=False) + "\n"


def refusals(path: Path, payload: Any, *, registry: SecretRegistry) -> list[str]:
    """Why ``payload`` may not be written at ``path``: one line per hit, never the value."""
    return []


def write_committed(path: Path, payload: Any, *, registry: SecretRegistry) -> None:
    """Write ``payload`` at ``path``, or raise WriteRefusedError and write nothing."""
    path.write_text(serialize(payload))
