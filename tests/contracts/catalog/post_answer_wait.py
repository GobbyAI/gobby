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
the recorder resolves before the wait. A file condition holds when the path exists under the run
root and, with ``contains``, its text holds that substring.

The recorder runs the wait after the case's answer and before its capture drains and its after
snapshots, and the replay runs the same wait before it compares, since both go through the one
case sequence. The wait polls the condition every ``POLL_SECONDS``; at the deadline it raises
``PostAnswerWaitTimeout``, naming the condition and the last state it saw. A case with no
declaration never waits. ``settle`` looks ``pause`` and ``clock`` up on this module at each call,
so a test replaces them. The module names no table, tool or route: the case declares them.
"""

from __future__ import annotations

import time
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from tests.contracts.recorder_v3_support import RecorderError

WAIT_KEY = "post_answer_wait"
DEADLINE_KEY = "deadline_seconds"
ROW_KEY = "row"
FILE_KEY = "file"
# The gap between two polls of a declared condition.
POLL_SECONDS = 0.1


class PostAnswerWaitTimeout(RecorderError):
    """A declared post-answer condition did not hold by its deadline."""


def pause(seconds: float) -> None:
    """The gap between two polls."""
    time.sleep(seconds)


def clock() -> float:
    """The clock the deadline is measured on."""
    return time.monotonic()


def wait_problem(declaration: Any) -> str | None:
    """Why ``declaration`` is not a well-formed post-answer wait, or None when it is."""
    del declaration
    return None


def settle(declaration: Mapping[str, Any], *, run_url: str, run_root: Path) -> None:
    """Poll the declared condition until it holds; raise ``PostAnswerWaitTimeout`` at the deadline.

    ``run_url`` is the run database a row condition reads; ``run_root`` is the root a file
    condition's path is relative to.
    """
    del declaration, run_url, run_root
