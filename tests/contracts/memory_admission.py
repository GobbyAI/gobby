"""The memory HTTP admission matrix: one case per ledger row and caller class.

A cell names one route, one method and one caller class, and the committed case that records
how the daemon answers that caller there. The names and shapes match the sessions chunk's
admission matrix helper, so the later lander folds the two into one module:

- ``CALLER_CLASSES`` lists the caller classes in their shared order. An agent token whose
  session matches the request is ``own_session_token``; one whose session does not match is
  ``agent_token``.
- ``Cell(route, method, caller, case_name)``; ``case_name`` is
  ``<family>_admission_<method>_<route-slug>_<caller>``, where the route slug is the route in
  lower case with every run of other characters than letters and digits made one ``_``.
- ``build_cells`` keeps the given row order and, within a row, the ``CALLER_CLASSES`` order and
  then ``extra``.
- ``policy_rows`` reads the send policy's routes whose path is a prefix or lies under it.
"""

from __future__ import annotations

import re
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import Any

CALLER_CLASSES: tuple[str, ...] = (
    "none",
    "api_key",
    "local_operator",
    "cookie",
    "managed_cookie",
    "agent_token",
    "own_session_token",
    "machine_key_selector",
    "api_key_selector",
    "break_glass_selector",
)
_NON_SLUG = re.compile(r"[^a-z0-9]+")


@dataclass(frozen=True)
class Cell:
    """One admission case: a caller class on one method and route."""

    route: str
    method: str
    caller: str
    case_name: str


def route_slug(route: str) -> str:
    """The route as one snake-case word: ``/api/a/{a_id}/b`` becomes ``api_a_a_id_b``."""
    return _NON_SLUG.sub("_", route.lower()).strip("_")


def cell_case_name(family: str, method: str, route: str, caller: str) -> str:
    """``<family>_admission_<method>_<route-slug>_<caller>``."""
    return f"{family}_admission_{method.lower()}_{route_slug(route)}_{caller}"


def build_cells(
    family: str, rows: Sequence[tuple[str, str]], *, extra: Sequence[str] = ()
) -> list[Cell]:
    """The cells of ``rows`` (method, route) for every caller class, then each ``extra`` caller."""
    return [
        Cell(
            route=route,
            method=method,
            caller=caller,
            case_name=cell_case_name(family, method, route, caller),
        )
        for method, route in rows
        for caller in (*CALLER_CLASSES, *extra)
    ]


def _under(route: str, prefix: str) -> bool:
    return route == prefix or route.startswith(f"{prefix.rstrip('/')}/")


def policy_rows(policy: Mapping[str, Any], prefix: str) -> list[tuple[str, str]]:
    """The (method, route) pairs of the policy's routes under ``prefix``, once each, in order."""
    found: list[tuple[str, str]] = []
    for pairs in (policy.get("routes") or {}).values():
        for pair in pairs:
            row = (str(pair["method"]), str(pair["route"]))
            if _under(row[1], prefix) and row not in found:
                found.append(row)
    return found
