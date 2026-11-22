"""Pin modules of the v3 corpus: one tuple of a family's case file names in manifest order.

``write_pins`` writes ``tests/contracts/v3_pins/<family>.py`` through the one writer. The recorder
runs it as ``--pins`` with ``--family``; it reads the manifest and the case templates only and
starts no daemon. The module's constant is the family name in upper case.
"""

from __future__ import annotations

import json
from pathlib import Path

from tests.contracts import corpus_v3, pilot_writer
from tests.contracts.recorder_v3_redact import SecretRegistry

PIN_DIR = Path(__file__).resolve().parent / "v3_pins"


class PinError(ValueError):
    """The family is not in the manifest; no pin module was written."""


def pin_text(family: str, file_names: list[str]) -> str:
    """The source of a family's pin module."""
    constant = family.upper()
    summary = (
        f"Case files of the {family} family in manifest order, written by the recorder's --pins."
    )
    lines = [f'"""{summary}"""', ""]
    if file_names:
        lines.append(f"{constant}: tuple[str, ...] = (")
        lines.extend(f'    "{name}",' for name in file_names)
        lines.append(")")
    else:
        lines.append(f"{constant}: tuple[str, ...] = ()")
    return "\n".join(lines) + "\n"


def write_pins(
    family: str, *, corpus_dir: Path = corpus_v3.V3_DIR, out_dir: Path = PIN_DIR
) -> Path:
    """Write the pin module of ``family`` into ``out_dir`` and return its path."""
    manifest = json.loads((corpus_dir / "manifest.json").read_text())
    if family not in manifest.get("families", {}):
        raise PinError(f"family {family} is not in the manifest")
    file_names = [
        str(name)
        for name in manifest.get("cases", [])
        if json.loads((corpus_dir / "templates" / str(name)).read_text()).get("family") == family
    ]
    path = out_dir / f"{family}.py"
    pilot_writer.write_committed(
        path, pin_text(family, file_names), registry=SecretRegistry(), scratch_root=out_dir
    )
    return path
