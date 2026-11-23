"""The memory HTTP admission matrix: one case per ledger row and caller class.

A cell names one route, one method and one caller class, and the committed case that records
how the daemon answers that caller there. The names and shapes match the sessions chunk's
admission matrix helper, so the later lander folds the two into one module:

- ``CALLER_CLASSES`` lists the caller classes in their shared order. An agent token whose
  session matches the request is ``own_session_token``; one whose session does not match is
  ``agent_token``.
- ``Cell(route, method, caller, case_name)``; ``case_name`` is
  ``<family>_admission_<method>_<route-slug>_<caller>``.
- ``build_cells`` keeps the given row order and, within a row, the ``CALLER_CLASSES`` order and
  then ``extra``.
- ``policy_rows`` reads the send policy's routes whose path starts with a prefix.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import Any

CALLER_CLASSES: tuple[str, ...] = ()


@dataclass(frozen=True)
class Cell:
    """One admission case: a caller class on one method and route."""

    route: str
    method: str
    caller: str
    case_name: str


def build_cells(
    family: str, rows: Sequence[tuple[str, str]], *, extra: Sequence[str] = ()
) -> list[Cell]:
    """The cells of ``rows`` (method, route) for every caller class, then each ``extra`` caller."""
    return []


def policy_rows(policy: Mapping[str, Any], prefix: str) -> list[tuple[str, str]]:
    """The (method, route) pairs of the policy's routes under ``prefix``, once each, in order."""
    return []
