"""The admission matrix builder: one credential cell per caller class on each inventoried route.

The HTTP families of the sessions, agents and worktree corpora record each route's answer for
every caller class the map names (rulings R6, C4). The rows come from the route inventory in
``pilot_policy.json``, read by path prefix; the builder crosses them with the caller classes in
a fixed order, so a family's cell list, and each cell's case name, is the same on every run.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import Any

# The ten caller classes every admission row records, in cell order.
CALLER_CLASSES: tuple[str, ...] = ()
# The credentialed CORS preflight, recorded on the sessions rows only.
SESSIONS_EXTRA: tuple[str, ...] = ()
# The forged identity header and the non-loopback or wrong break-glass value, recorded on the
# two operator-only sessions rows.
OPERATOR_ONLY_EXTRA: tuple[str, ...] = ()


@dataclass(frozen=True)
class Cell:
    """One admission cell: a route and method sent by one caller class, and its case name."""

    route: str
    method: str
    caller: str
    case_name: str


def build_cells(
    family: str, rows: Sequence[tuple[str, str]], *, extra: Sequence[str] = ()
) -> list[Cell]:
    """The cells of ``rows`` (``(method, route)`` pairs), rows in order, callers then ``extra``."""
    return []


def policy_rows(policy: Mapping[str, Any], prefix: str) -> list[tuple[str, str]]:
    """The ``(method, route)`` pairs of the policy's route inventory under the path ``prefix``."""
    return []
