"""Record ``literal_shell_workdir`` rows from live Python.

Run from the repository root with the repository's interpreter:

    GOBBY_CORPUS_RECORD=1 PYTHONPATH=src python \
        crates/gworkflows/tests/fixtures/literal_shell_workdir/record_cases.py

Each row's ``command`` goes through ``gobby.hooks.shell_execution.literal_shell_workdir``; the
result (a directory or null) is stored as ``expect``. A row may give its command as a
``repeat`` of a fragment instead, for the length and token bounds. The recorder prints the source
line each row returns from, so the rows can be checked to reach each early return once.
"""

from __future__ import annotations

import json
import os
import sys
from pathlib import Path
from types import FrameType
from typing import Any

from gobby.hooks import shell_execution

CASES = Path(__file__).with_name("cases.json")
RECORD_ENV = "GOBBY_CORPUS_RECORD"


def command_of(row: dict[str, Any]) -> str:
    repeat = row.get("repeat")
    if repeat is None:
        return row["command"]
    return repeat["prefix"] + repeat["fragment"] * repeat["count"]


def returning_line(command: str) -> tuple[str | None, int]:
    code = shell_execution.literal_shell_workdir.__code__
    last = 0

    def trace(frame: FrameType, event: str, _arg: Any) -> Any:
        nonlocal last
        if frame.f_code is not code:
            return None
        if event in {"line", "return"}:
            last = frame.f_lineno
        return trace

    sys.settrace(trace)
    try:
        result = shell_execution.literal_shell_workdir(command)
    finally:
        sys.settrace(None)
    return result, last


def main() -> int:
    if os.environ.get(RECORD_ENV) != "1":
        print(f"set {RECORD_ENV}=1 to record", file=sys.stderr)
        return 2
    document = json.loads(CASES.read_text())
    for row in document["rows"]:
        result, line = returning_line(command_of(row))
        row["expect"] = result
        print(f"{row['id']}: line {line}, {'proven' if result else 'none'}")
    CASES.write_text(json.dumps(document, indent=2, ensure_ascii=False) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
