"""The aggregate time gate of the pilot replay targets.

It reads the junit files of the six replay targets from one scratch directory and fails when any
target took more than 600 s, when all of them took more than 1,800 s together, or when a file is
missing, unreadable or reports no test, or holds a test suite whose time is missing, negative or
not finite or whose test count is negative. The wall time of a target is the ``time`` attribute of its
junit test suites, which includes fixture setup and teardown, so daemon starts are inside it.

Run as a script with the scratch directory: ``python tests/contracts/pilot_time_gate.py <dir>``.
It imports nothing from the test tree, so it runs from any working directory.
"""

from __future__ import annotations

import argparse
import math
import sys
import xml.etree.ElementTree as ElementTree
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path

TARGET_LIMIT_SECONDS = 600.0
TOTAL_LIMIT_SECONDS = 1800.0
TARGETS = ("tasks_http", "tasks_mcp", "hooks_closure", "gateway", "callers", "a1")
# The sessions, agents and worktree corpora's replay targets: a second set with the same limits,
# checked apart from the pilot's six by passing it to junit_files and check_times. main() still
# gates only the pilot's six; no script entry point reads this set yet.
SESSIONS_AGENTS_TARGETS = (
    "sessions_http",
    "sessions_mcp",
    "agents_http",
    "agents_mcp",
    "worktrees",
    "worktrees_http",
)


@dataclass(frozen=True)
class TargetTime:
    """One junit file's test count and wall time, or why it could not be read."""

    path: Path
    tests: int = 0
    seconds: float = 0.0
    problem: str | None = None


def junit_files(scratch: Path, targets: Sequence[str] = TARGETS) -> list[Path]:
    """The junit files the replay ``targets`` (the pilot's six by default) write into
    ``scratch``, in target order."""
    return [scratch / f"pilot-{target}.xml" for target in targets]


def read_time(path: Path) -> TargetTime:
    """The test count and wall time of one junit file, summed over its test suites."""
    if not path.is_file():
        return TargetTime(path, problem=f"{path.name}: the junit file is missing")
    try:
        root = ElementTree.parse(path).getroot()
    except ElementTree.ParseError:
        return TargetTime(path, problem=f"{path.name}: the junit file is not readable XML")
    suites = [root] if root.tag == "testsuite" else list(root.iter("testsuite"))
    counts: list[int] = []
    times: list[float] = []
    for suite in suites:
        written = suite.get("time")
        if written is None:
            return TargetTime(path, problem=f"{path.name}: a test suite has no time")
        try:
            count, measured = int(suite.get("tests", "0")), float(written)
        except ValueError:
            return TargetTime(path, problem=f"{path.name}: a test count or time is not a number")
        if not math.isfinite(measured):
            return TargetTime(path, problem=f"{path.name}: a test suite time is not finite")
        if measured < 0:
            return TargetTime(path, problem=f"{path.name}: a test suite has a negative time")
        if count < 0:
            return TargetTime(path, problem=f"{path.name}: a test suite has a negative test count")
        counts.append(count)
        times.append(measured)
    tests, seconds = sum(counts), sum(times)
    if not suites or tests <= 0:
        return TargetTime(path, problem=f"{path.name}: the junit file reports no test")
    return TargetTime(path, tests=tests, seconds=seconds)


def check_times(junit_files: Sequence[Path]) -> list[str]:
    """The limit violations of the given junit files; an empty list passes the gate."""
    problems: list[str] = []
    total = 0.0
    for path in junit_files:
        measured = read_time(path)
        if measured.problem is not None:
            problems.append(measured.problem)
            continue
        total += measured.seconds
        if measured.seconds > TARGET_LIMIT_SECONDS:
            problems.append(
                f"{path.name}: {measured.seconds:.1f} s is over the {TARGET_LIMIT_SECONDS:.0f} s "
                "target limit"
            )
    if total > TOTAL_LIMIT_SECONDS:
        problems.append(
            f"the targets took {total:.1f} s together, over the {TOTAL_LIMIT_SECONDS:.0f} s limit"
        )
    return problems


def main(argv: Sequence[str] | None = None) -> int:
    """Print each target's time and the sum; exit 1 when the gate fails."""
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("scratch", type=Path)
    args = parser.parse_args(argv)
    files = junit_files(args.scratch)
    total = 0.0
    for path in files:
        measured = read_time(path)
        if measured.problem is None:
            total += measured.seconds
            print(f"{path.name}: {measured.tests} tests, {measured.seconds:.1f} s")
    print(f"total: {total:.1f} s")
    problems = check_times(files)
    for problem in problems:
        print(problem, file=sys.stderr)
    return 1 if problems else 0


if __name__ == "__main__":
    raise SystemExit(main())
