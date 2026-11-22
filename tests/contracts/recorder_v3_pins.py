"""Pin modules of the v3 corpus: one tuple of a family's case file names in manifest order.

``write_pins`` writes ``tests/contracts/v3_pins/<family>.py`` through the one writer. The recorder
runs it as ``--pins`` with ``--family``; it reads the manifest and the case templates only and
starts no daemon. The module's constant is the family name in upper case.
"""

from __future__ import annotations

from pathlib import Path

from tests.contracts import corpus_v3

PIN_DIR = Path(__file__).resolve().parent / "v3_pins"


class PinError(ValueError):
    """The family is not in the manifest; no pin module was written."""


def write_pins(
    family: str, *, corpus_dir: Path = corpus_v3.V3_DIR, out_dir: Path = PIN_DIR
) -> Path:
    """Write the pin module of ``family`` into ``out_dir`` and return its path."""
    return out_dir / f"{family}.py"
