"""The admission matrix builder: one credential cell per caller class on each inventoried route.

The HTTP families of the sessions, agents and worktree corpora record each route's answer for
every caller class the map names, through one public API that every recording family shares.
The rows come from a route inventory, read by path prefix: any mapping with a ``routes`` key of
route blocks, which is ``pilot_policy.json``, a family's own ``family_policy/<family>.json``, or
the two merged. The builder crosses the rows with the caller classes in a fixed order, so a
family's cell list, and each cell's case name, is the same on every run, and no two cells share
a case name.
"""

from __future__ import annotations

import re
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from typing import Any

# The ten caller classes every admission row records, in cell order.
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
# The credentialed CORS preflight, recorded on the sessions rows only.
SESSIONS_EXTRA: tuple[str, ...] = ("cors_preflight",)
# The forged identity header and the non-loopback or wrong break-glass value, recorded on the
# two operator-only sessions rows.
OPERATOR_ONLY_EXTRA: tuple[str, ...] = ("forged_identity", "wrong_break_glass")

_EXTRAS = frozenset((*SESSIONS_EXTRA, *OPERATOR_ONLY_EXTRA))
_NON_ALNUM = re.compile(r"[^a-z0-9]+")
# A ``{name}`` (or ``{name:converter}``) template segment; the policy also spells one as ``*``.
_NAMED = re.compile(r"\{[^{}/]+\}")
_PREFLIGHT = "OPTIONS"
# The length the corpus redaction reads as a minted proof value (pilot ruling O41 item 11).
PROOF_VALUE_LENGTH = 43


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
    """The cells of ``rows`` (``(method, route)`` pairs), rows in order, callers then ``extra``.

    Raises ``ValueError`` on a repeated row, on an extra outside the ruled extras, on an extra
    that repeats a caller class or another extra, and on two distinct rows that name a cell
    alike (routes that differ only in punctuation slug alike), since each would give two cells
    one case name.
    """
    callers = _callers(extra)
    seen: set[tuple[str, str]] = set()
    named: dict[str, tuple[str, str]] = {}
    cells: list[Cell] = []
    for method, route in rows:
        if (method, route) in seen:
            raise ValueError(f"admission matrix: the row {method} {route} repeats")
        seen.add((method, route))
        stem = f"{family}_admission_{method.lower()}_{_slug(route)}"
        for caller in callers:
            case_name = _case_name(f"{stem}_{caller}")
            earlier = named.get(case_name)
            if earlier is not None:
                raise ValueError(
                    f"admission matrix: the rows {earlier[0]} {earlier[1]} and {method} {route}"
                    f" both name the case {case_name}"
                )
            named[case_name] = (method, route)
            cells.append(Cell(route=route, method=method, caller=caller, case_name=case_name))
    return cells


def policy_rows(policy: Mapping[str, Any], prefix: str) -> list[tuple[str, str]]:
    """The ``(method, route)`` pairs of the policy's route inventory under the path ``prefix``.

    Every route block is read in order; a route is under ``prefix`` when its leading path
    segments equal the prefix's. Preflight (``OPTIONS``) pairs are skipped, since a preflight
    cell is an extra caller of its route, not a row. Spellings that differ only in a ``{name}``
    versus ``*`` segment are one row, kept at its first position and spelled with the named
    segments any of its spellings carry.
    """
    wanted = prefix.rstrip("/").split("/")
    rows: list[tuple[str, list[str]]] = []
    by_shape: dict[tuple[str, tuple[str, ...]], int] = {}
    for pairs in policy.get("routes", {}).values():
        for pair in pairs:
            method, route = str(pair["method"]), str(pair["route"])
            parts = route.split("/")
            if method == _PREFLIGHT or parts[: len(wanted)] != wanted:
                continue
            shape = (method, tuple("*" if _is_variable(part) else part for part in parts))
            index = by_shape.get(shape)
            if index is None:
                by_shape[shape] = len(rows)
                rows.append((method, parts))
                continue
            kept = rows[index][1]
            for position, part in enumerate(parts):
                if kept[position] == "*" and _NAMED.fullmatch(part):
                    kept[position] = part
    return [(method, "/".join(parts)) for method, parts in rows]


def _callers(extra: Sequence[str]) -> tuple[str, ...]:
    for caller in extra:
        if caller in CALLER_CLASSES:
            raise ValueError(f"admission matrix: the extra {caller!r} repeats a caller class")
        if caller not in _EXTRAS:
            raise ValueError(f"admission matrix: the extra {caller!r} is not a ruled extra")
    if len(set(extra)) != len(extra):
        raise ValueError("admission matrix: an extra repeats")
    return (*CALLER_CLASSES, *extra)


def _case_name(name: str) -> str:
    """``name``, with ``_case`` appended when it is exactly the proof-value length.

    A 43-character run of ``[A-Za-z0-9_-]`` is what the corpus redaction reads as a minted key,
    so pilot ruling O41 item 11 gives such a case name the suffix; every other name is unchanged.
    """
    return f"{name}_case" if len(name) == PROOF_VALUE_LENGTH else name


def _is_variable(part: str) -> bool:
    return part == "*" or _NAMED.fullmatch(part) is not None


def _slug(route: str) -> str:
    """The route without ``/api/`` and braces, each run of non-alphanumerics one ``_``."""
    path = route.removeprefix("/api/").lstrip("/")
    return _NON_ALNUM.sub("_", path.replace("{", "").replace("}", "").lower()).strip("_")
