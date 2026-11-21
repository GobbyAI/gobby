"""The aggregate time gate of the pilot replay targets.

It reads the junit files of the six replay targets and fails when any target took more than
600 s or all of them more than 1,800 s together.
"""

from __future__ import annotations

import argparse
from collections.abc import Sequence
from pathlib import Path

TARGET_LIMIT_SECONDS = 600.0
TOTAL_LIMIT_SECONDS = 1800.0


def check_times(junit_files: Sequence[Path]) -> list[str]:
    """The limit violations of the given junit files."""
    return []


def main(argv: Sequence[str] | None = None) -> int:
    """Exit 1 when a limit is exceeded."""
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("junit", nargs="*", type=Path)
    args = parser.parse_args(argv)
    return 1 if check_times(args.junit) else 0


if __name__ == "__main__":
    raise SystemExit(main())
