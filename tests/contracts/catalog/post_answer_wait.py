"""A v3 case's declared post-answer wait: a row or file condition polled up to a deadline.

Some invocations answer before the background work they start has settled: a start call answers
``running`` while its work goes on. A case that records the settled outcome declares, under
``post_answer_wait``, the condition that marks it and a deadline::

    {"row": {"table": ..., "where": {<column>: <value>, ...}, "column": ..., "in": [...]},
     "deadline_seconds": <positive number>}
    {"file": {"path": <relative to the run root>, "contains": <text, optional>},
     "deadline_seconds": <positive number>}

A row condition holds when at least one row of ``table`` matches every ``where`` pair and each
matching row's ``column`` value is in ``in``; a ``where`` value may carry a seed placeholder
(``@run_id:<label>@`` and the others ``recorder_v3_seeds.resolve_placeholders`` resolves), which
the recorder resolves before the wait. Values compare in their text form (a column's ``::text``
against a JSON string as written, a number in its decimal form, a boolean as ``true``/``false``),
and a JSON null matches SQL NULL. A file condition holds when the path exists under the run root
and, with ``contains``, its text holds that substring.

The recorder runs the wait after the case's answer and before its capture drains and its after
snapshots, and the replay runs the same wait before it compares, since both go through the one
case sequence. The wait polls the condition every ``POLL_SECONDS``; at the deadline it raises
``PostAnswerWaitTimeout``, naming the condition and the last state it saw. A case with no
declaration never waits. ``settle`` looks ``pause`` and ``clock`` up on this module at each call,
so a test replaces them. The module names no table, tool or route: the case declares them.
"""

from __future__ import annotations

import math
import re
import time
from collections.abc import Mapping
from pathlib import Path, PurePosixPath
from typing import Any

import psycopg
from psycopg import sql

from tests.contracts.recorder_v3_seeds import SeededCase, resolve_placeholders
from tests.contracts.recorder_v3_support import RecorderError

WAIT_KEY = "post_answer_wait"
DEADLINE_KEY = "deadline_seconds"
ROW_KEY = "row"
FILE_KEY = "file"
WAIT_KEYS = (ROW_KEY, FILE_KEY, DEADLINE_KEY)
ROW_KEYS = ("table", "where", "column", "in")
FILE_KEYS = ("path", "contains")
# The gap between two polls of a declared condition.
POLL_SECONDS = 0.1
# The longest stretch of a file's last text a deadline failure quotes.
SEEN_TEXT_LIMIT = 200
# A column name, and a table name that may carry its schema.
_NAME = re.compile(r"[a-z_][a-z0-9_]*")
_TABLE = re.compile(r"[a-z_][a-z0-9_]*(?:\.[a-z_][a-z0-9_]*)?")


class PostAnswerWaitTimeout(RecorderError):
    """A declared post-answer condition did not hold by its deadline."""


def pause(seconds: float) -> None:
    """The gap between two polls."""
    time.sleep(seconds)


def clock() -> float:
    """The clock the deadline is measured on."""
    return time.monotonic()


def _is_scalar(value: Any) -> bool:
    return value is None or isinstance(value, str | int | float | bool)


def _unknown(declared: Mapping[str, Any], known: tuple[str, ...]) -> str | None:
    return next((key for key in declared if key not in known), None)


def _row_problem(row: Any) -> str | None:
    if not isinstance(row, dict):
        return "post_answer_wait row must be an object"
    if (unknown := _unknown(row, ROW_KEYS)) is not None:
        return f"post_answer_wait row has unknown key '{unknown}'"
    if (missing := next((key for key in ROW_KEYS if key not in row), None)) is not None:
        return f"post_answer_wait row needs {missing}"
    if not isinstance(row["table"], str) or _TABLE.fullmatch(row["table"]) is None:
        return "post_answer_wait row table must be a lowercase SQL name"
    if not isinstance(row["column"], str) or _NAME.fullmatch(row["column"]) is None:
        return "post_answer_wait row column must be a lowercase SQL name"
    where = row["where"]
    if (
        not isinstance(where, dict)
        or not where
        or not all(_NAME.fullmatch(key) and _is_scalar(item) for key, item in where.items())
    ):
        return "post_answer_wait row where must be a non-empty object of column values"
    values = row["in"]
    if not isinstance(values, list) or not values or not all(map(_is_scalar, values)):
        return "post_answer_wait row in must be a non-empty list of values"
    return None


def _file_problem(condition: Any) -> str | None:
    if not isinstance(condition, dict):
        return "post_answer_wait file must be an object"
    if (unknown := _unknown(condition, FILE_KEYS)) is not None:
        return f"post_answer_wait file has unknown key '{unknown}'"
    if "path" not in condition:
        return "post_answer_wait file needs path"
    path = condition["path"]
    if (
        not isinstance(path, str)
        or not path
        or path.startswith("/")
        or ".." in PurePosixPath(path).parts
    ):
        return "post_answer_wait file path must be relative to the run root with no '..' segment"
    if "contains" in condition and not isinstance(condition["contains"], str):
        return "post_answer_wait file contains must be a string"
    return None


def wait_problem(declaration: Any) -> str | None:
    """Why ``declaration`` is not a well-formed post-answer wait, or None when it is.

    The checks run in this order, as the Rust loader runs them: an object, no unknown key, a
    deadline, a positive deadline, exactly one condition, then that condition's shape.
    """
    if not isinstance(declaration, dict):
        return "post_answer_wait must be an object"
    if (unknown := _unknown(declaration, WAIT_KEYS)) is not None:
        return f"post_answer_wait has unknown key '{unknown}'"
    if DEADLINE_KEY not in declaration:
        return f"post_answer_wait needs {DEADLINE_KEY}"
    deadline = declaration[DEADLINE_KEY]
    if (
        isinstance(deadline, bool)
        or not isinstance(deadline, int | float)
        or not math.isfinite(deadline)
        or deadline <= 0
    ):
        return f"post_answer_wait {DEADLINE_KEY} must be a positive number"
    if (ROW_KEY in declaration) == (FILE_KEY in declaration):
        return "post_answer_wait needs exactly one of row or file"
    if ROW_KEY in declaration:
        return _row_problem(declaration[ROW_KEY])
    return _file_problem(declaration[FILE_KEY])


def _text_form(value: Any) -> str | None:
    """A JSON scalar in the text form a column's ``::text`` cast compares against."""
    if value is None:
        return None
    if isinstance(value, bool):
        return "true" if value else "false"
    return str(value)


def _row_state(row: Mapping[str, Any], run_url: str) -> tuple[bool, str]:
    """Whether the row condition holds, and what the poll saw."""
    schema, _, name = str(row["table"]).rpartition(".")
    table = sql.Identifier(schema, name) if schema else sql.Identifier(name)
    tests: list[sql.Composable] = []
    params: list[str] = []
    for column, value in row["where"].items():
        text = _text_form(value)
        if text is None:
            tests.append(sql.SQL("{} IS NULL").format(sql.Identifier(column)))
        else:
            tests.append(sql.SQL("{}::text = %s").format(sql.Identifier(column)))
            params.append(text)
    query = sql.SQL("SELECT {column}::text FROM {table} WHERE {where}").format(
        column=sql.Identifier(row["column"]), table=table, where=sql.SQL(" AND ").join(tests)
    )
    with psycopg.connect(run_url, autocommit=True) as connection:
        seen = [found for (found,) in connection.execute(query, params).fetchall()]
    if not seen:
        return False, "no matching row"
    wanted = {_text_form(value) for value in row["in"]}
    held = all(found in wanted for found in seen)
    return held, f"{row['column']} values {sorted(seen, key=str)!r}"


def _file_state(condition: Mapping[str, Any], run_root: Path) -> tuple[bool, str]:
    """Whether the file condition holds, and what the poll saw."""
    path = run_root / str(condition["path"])
    if not path.is_file():
        return False, "absent"
    if "contains" not in condition:
        return True, "present"
    text = path.read_text(errors="replace")
    return str(condition["contains"]) in text, f"text {text[:SEEN_TEXT_LIMIT]!r}"


def _described(declaration: Mapping[str, Any]) -> str:
    if ROW_KEY in declaration:
        row = declaration[ROW_KEY]
        return f"row of {row['table']} where {row['where']!r} with {row['column']} in {row['in']!r}"
    condition = declaration[FILE_KEY]
    if "contains" in condition:
        return f"file {condition['path']} containing {condition['contains']!r}"
    return f"file {condition['path']}"


def settle(declaration: Mapping[str, Any], *, run_url: str, run_root: Path) -> None:
    """Poll the declared condition until it holds; raise ``PostAnswerWaitTimeout`` at the deadline.

    ``run_url`` is the run database a row condition reads; ``run_root`` is the root a file
    condition's path is relative to.
    """
    deadline = float(declaration[DEADLINE_KEY])
    start = clock()
    while True:
        if ROW_KEY in declaration:
            held, seen = _row_state(declaration[ROW_KEY], run_url)
        else:
            held, seen = _file_state(declaration[FILE_KEY], run_root)
        if held:
            return
        if clock() - start >= deadline:
            raise PostAnswerWaitTimeout(
                f"post_answer_wait {_described(declaration)} did not hold within "
                f"{deadline:g}s; last seen: {seen}"
            )
        pause(POLL_SECONDS)


def settle_case(
    case: Mapping[str, Any], *, run_url: str, run_root: Path, seeded: SeededCase
) -> None:
    """Run ``case``'s declared wait with its seed placeholders resolved; without one, return."""
    declaration = case.get(WAIT_KEY)
    if declaration is None:
        return
    name = str(case.get("name"))
    resolved = resolve_placeholders(declaration, seeded=seeded, case_name=name)
    try:
        settle(resolved, run_url=run_url, run_root=run_root)
    except PostAnswerWaitTimeout as error:
        raise PostAnswerWaitTimeout(f"{name}: {error}") from error
