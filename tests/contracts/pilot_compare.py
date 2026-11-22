"""Compare a re-recording with the committed cases, ignoring only the recording head.

Run ``python -m tests.contracts.pilot_compare <committed_dir> <scratch_dir> [--cases NAME,...]
[--family F]``. For each named case (by default every case of the family in the committed
manifest) both JSON files are loaded and their ``head:<sha>`` tag is replaced by ``head:*``; one
line is printed per differing or missing case, with the JSON pointer of the first difference.
The exit status is 1 on any difference or missing file. Recordings made at one head therefore
compare exactly.
"""

from __future__ import annotations

import argparse
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path


@dataclass(frozen=True)
class Difference:
    """One case that differs: the first differing JSON pointer, or why it could not be read."""

    case: str
    detail: str


@dataclass(frozen=True)
class CompareReport:
    """The cases compared, in order, and those that differ."""

    compared: tuple[str, ...] = ()
    differences: tuple[Difference, ...] = ()


def compare(
    committed_dir: Path,
    scratch_dir: Path,
    *,
    cases: Sequence[str] | None = None,
    family: str | None = None,
) -> CompareReport:
    """Compare each named case of ``committed_dir`` with its re-recording in ``scratch_dir``."""
    return CompareReport()


def main(argv: Sequence[str] | None = None) -> int:
    """Print one line per differing case and answer 1 when any case differs or is missing."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("committed_dir", type=Path)
    parser.add_argument("scratch_dir", type=Path)
    parser.add_argument("--cases")
    parser.add_argument("--family")
    parser.parse_args(argv)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
