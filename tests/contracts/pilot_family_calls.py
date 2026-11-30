"""Family files declare daemon-side calls and synthetic pipeline names beside the pilot's lists.

A family file's optional ``daemon_side`` list holds entries in the shape of the pilot's list: an
``mcp_call`` names its server and tool, a ``pipeline_mcp_step`` its server and tool and may name
its pipeline, and a ``run_command`` its argv. Its optional ``pipelines`` list names the pipelines
a case of that family may run on the pipeline run route. Each entry and name is declared once,
across the pilot and every family. A bundled definition name is refused in either key, so a
family declares synthetic pipelines only; the bundled names are read from the shared definitions
directory, never written here.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from functools import cache
from typing import Any

from tests.contracts.pilot_policy import FamilyPolicyError

# Each daemon-side kind's required fields, then the fields it may give besides.
DAEMON_SIDE_FIELDS: dict[str, tuple[frozenset[str], frozenset[str]]] = {
    "mcp_call": (frozenset({"kind", "server", "tool"}), frozenset()),
    "pipeline_mcp_step": (frozenset({"kind", "server", "tool"}), frozenset({"pipeline"})),
    "run_command": (frozenset({"kind", "argv"}), frozenset()),
}


@cache
def _bundled_names() -> frozenset[str]:
    from tests.fixtures.bundled_references import bundled_references

    return bundled_references().names


def _text(value: Any) -> bool:
    return isinstance(value, str) and bool(value)


def _entry_key(entry: Mapping[str, Any]) -> str:
    return json.dumps(entry, sort_keys=True)


def _check_entry(label: str, entry: Mapping[str, Any]) -> None:
    kind = entry.get("kind")
    # A JSON list or object kind is unhashable, so it is refused before the membership test.
    if not isinstance(kind, str) or kind not in DAEMON_SIDE_FIELDS:
        raise FamilyPolicyError(f"{label} has an unknown daemon-side kind {kind!r}")
    required, optional = DAEMON_SIDE_FIELDS[kind]
    if set(entry) - required - optional or required - set(entry):
        raise FamilyPolicyError(
            f"{label} must give {sorted(required)} and may give only {sorted(optional)} besides"
        )
    if kind == "run_command":
        argv = entry["argv"]
        if not isinstance(argv, list) or not argv or not all(_text(part) for part in argv):
            raise FamilyPolicyError(f"{label} names no argv")
        return
    if not _text(entry["server"]) or not _text(entry["tool"]):
        raise FamilyPolicyError(f"{label} names no server or no tool")
    if "pipeline" in entry:
        if not _text(entry["pipeline"]):
            raise FamilyPolicyError(f"{label} names no pipeline")
        if entry["pipeline"] in _bundled_names():
            raise FamilyPolicyError(
                f"{label} calls into a pipeline that is a bundled definition; a family declares"
                " synthetic pipelines only"
            )


def _check_daemon_side(
    seen: dict[str, set[Any]], document: Mapping[str, Any], name: str, policy: Mapping[str, Any]
) -> None:
    listed = seen.setdefault(
        "daemon_side", {_entry_key(item) for item in policy.get("daemon_side", [])}
    )
    entries = document.get("daemon_side", [])
    if not isinstance(entries, list) or not all(isinstance(e, Mapping) for e in entries):
        raise FamilyPolicyError(f"{name}: daemon_side must list call entries")
    for index, entry in enumerate(entries):
        label = f"{name}: the daemon-side entry {index}"
        _check_entry(label, entry)
        key = _entry_key(entry)
        if key in listed:
            raise FamilyPolicyError(f"{label} is already listed")
        listed.add(key)


def _check_pipelines(
    seen: dict[str, set[Any]], document: Mapping[str, Any], name: str, policy: Mapping[str, Any]
) -> None:
    listed = seen.setdefault("pipelines", {str(item) for item in policy.get("pipelines", [])})
    names = document.get("pipelines", [])
    if not isinstance(names, list) or not all(_text(pipeline) for pipeline in names):
        raise FamilyPolicyError(f"{name}: pipelines must list pipeline names")
    for index, pipeline in enumerate(names):
        if pipeline in _bundled_names():
            raise FamilyPolicyError(
                f"{name}: the pipeline name {index} is a bundled definition; a family lists"
                " synthetic pipelines only"
            )
        if pipeline in listed:
            raise FamilyPolicyError(f"{name}: the pipeline {pipeline} is already listed")
        listed.add(pipeline)


def admitted_pipelines(
    policy: Mapping[str, Any], families: Mapping[str, Mapping[str, Any]], case: Mapping[str, Any]
) -> list[Any]:
    """The pipeline names the pipeline run route admits for ``case``: the pilot's, then those of
    the case's own family; another family's names are never admitted."""
    family = families.get(str(case.get("family"))) if case.get("family") is not None else None
    return [*policy.get("pipelines", []), *(family or {}).get("pipelines", [])]


def check_family_calls(
    seen: dict[str, set[Any]], document: Mapping[str, Any], name: str, policy: Mapping[str, Any]
) -> None:
    """Refuse a malformed ``daemon_side`` or ``pipelines`` list, an entry or name the pilot or
    an earlier family already lists, and a bundled pipeline name; ``seen`` keeps what is listed
    across the family files."""
    _check_daemon_side(seen, document, name, policy)
    _check_pipelines(seen, document, name, policy)
