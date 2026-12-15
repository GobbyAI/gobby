"""Record Python's tab arrangement results for the native parity test in arrangement.rs.

Run from the repository root:
uv run --no-sync python -I crates/gterminals/src/workspace/tests/record_arrangement_cases.py \
    > crates/gterminals/src/workspace/tests/arrangement_cases.json
The output names the git blob of the Python source it ran, so a stale fixture is visible.
"""

import hashlib
import json
import sys
from pathlib import Path

SOURCE = "src/gobby/storage/workspace_layout.py"
COMMAND = (
    "uv run --no-sync python -I crates/gterminals/src/workspace/tests/record_arrangement_cases.py"
)

sys.path.insert(0, "src")


def git_blob(path: str) -> str:
    data = Path(path).read_bytes()
    return hashlib.sha1(b"blob %d\0" % len(data) + data).hexdigest()


def pane_id(index: int) -> str:
    return f"a3110000-0000-4000-8000-{index:012x}"


def chain(count: int) -> dict:
    """Panes 1..count as a right-leaning chain of even vertical splits."""
    node: dict = {"kind": "pane", "pane_id": pane_id(count)}
    for index in range(count - 1, 0, -1):
        node = {
            "kind": "split",
            "axis": "vertical",
            "ratio": 0.5,
            "children": [{"kind": "pane", "pane_id": pane_id(index)}, node],
        }
    return node


def run(panes: int, columns: int, rows: int | None, arrangement: str) -> dict:
    from gobby.storage.workspace_layout import (
        InvalidWorkspaceOpError,
        balanced_layout,
        tab_arrangement,
    )

    case: dict = {"panes": panes, "columns": columns, "rows": rows, "arrangement": arrangement}
    try:
        # The arrangement is an argument, so it is validated before the viewport.
        case["ok"] = balanced_layout(chain(panes), columns, rows, tab_arrangement(arrangement))
    except InvalidWorkspaceOpError as exc:
        case["err"] = ["invalid_op", str(exc)]
    return case


VIEWPORTS = [(80, 12), (161, 25), (170, 24), (242, 40), (400, 60), (81, 100), (500, 12)]

cases = [
    run(panes, columns, rows, arrangement)
    for arrangement in ("balanced", "tiled")
    for panes in range(1, 10)
    for columns, rows in VIEWPORTS
]
cases += [
    run(2, 79, 24, "balanced"),
    run(2, 80, None, "balanced"),
    run(2, 80, 11, "tiled"),
    run(2, 10, None, "grid"),
    run(2, 80, 24, "Balanced"),
    run(50, 80, 12, "balanced"),
    run(50, 80, 12, "tiled"),
    run(50, 400, 120, "balanced"),
]
header = {"source": SOURCE, "source_blob": git_blob(SOURCE), "command": COMMAND}
lines = [json.dumps(case, separators=(",", ":")) for case in cases]
print('{"recorded":' + json.dumps(header, separators=(",", ":")) + ',"cases":[')
print(",\n".join(lines))
print("]}")
