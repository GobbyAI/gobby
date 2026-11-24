"""Loader and replay for the in-process catalog cases: vector and call-log cases.

A family's cases live in ``catalog/<family>/*.json``. Each file is
``{"schema_version": 1, "family": <family>, "cases": [...]}`` and each case is:

- ``id``: unique within the family;
- ``kind``: ``"vector"`` (a pure function's answer) or ``"call_log"`` (the answer plus the
  ordered calls the function made into the captured collaborators);
- ``target``: the callable the case runs, a name in the replay's ``targets`` mapping or
  ``"<module>:<attribute>"``; a coroutine function is run to completion;
- ``args`` and ``kwargs``: plain JSON, so a Rust reader needs no Python object model (a family
  that needs a built object passes a builder through ``targets``);
- ``clock`` (optional): ``{"instant": <aware ISO 8601>, "targets": [...]}``, see ``clock``;
- ``capture`` (``call_log`` only): ``[{"target": "<module>:<attribute>", "result"?: <JSON>,
  "error"?: <text>}]``; a ``result`` answers in place of the real callable, an ``error`` fails
  the call with ``CapturedFailure``, and neither passes the call through;
- ``expect``: what ``replay_case`` returns, filled by the recorder.

``replay_case`` returns ``{"result": <JSON>}`` or ``{"raises": {"type": <name>, "message":
<text>}}``, plus ``"calls"`` for a ``call_log`` case. Each call is ``{"target", "args",
"kwargs", "outcome"}`` with ``outcome`` one of ``"ok"``, ``"scripted"`` and ``"failed"``.
``jsonable`` turns a datetime into its ISO text, a dataclass into its fields, a tuple into a
list and a mapping's keys into text.
"""

from __future__ import annotations

from collections.abc import Callable, Iterator, Mapping, Sequence
from contextlib import contextmanager
from pathlib import Path
from typing import Any

CATALOG_DIR = Path(__file__).resolve().parent
SCHEMA_VERSION = 1
FAMILIES = (
    "catalog_tpl",
    "catalog_skills",
    "catalog_plans",
    "catalog_cron",
    "catalog_src",
    "catalog_ai",
)
CASE_KINDS = ("vector", "call_log")


class CorpusError(ValueError):
    """A catalog case file is refused; the message names the file or the case."""


class CapturedFailure(RuntimeError):
    """The failure a ``capture`` entry with an ``error`` injects into its collaborator."""


class CallLog:
    """The ordered calls into the captured collaborators of one replay."""

    def __init__(self) -> None:
        self.calls: list[dict[str, Any]] = []


@contextmanager
def capture_calls(specs: Sequence[Mapping[str, Any]]) -> Iterator[CallLog]:
    """Wrap each ``specs`` target for the block and log every call it receives, in order."""
    yield CallLog()


def jsonable(value: Any) -> Any:
    """``value`` as plain JSON in the committed form."""
    return value


def load_family(family: str, root: Path = CATALOG_DIR) -> list[dict[str, Any]]:
    """Every case of ``family`` under ``root``, in file and case order.

    Raises ``CorpusError`` for a family outside ``FAMILIES``, a stale ``schema_version``, a file
    whose ``family`` is another, an unknown case kind or a duplicate case id.
    """
    return []


def replay_case(
    case: Mapping[str, Any], *, targets: Mapping[str, Callable[..., Any]] | None = None
) -> dict[str, Any]:
    """Run one case under its clock and captures and return the observed ``expect`` block."""
    return {}
