"""Goldens that no longer match the CLI templates they were recorded from.

A recording copies its template's authored fields and adds what the run observed: the
``response``, a ``head:`` provenance tag, and a ``recorded`` value on each ``db_delta`` entry and
side effect. A family golden is current when stripping those additions gives back its template
exactly. A template edited after its recording, or a template with no golden in the manifest
yet, means the family needs a re-record.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from typing import Any

from tests.contracts import pilot_family

_RECORDED_FIELDS = ("db_delta", "side_effects")


def _authored(golden: Mapping[str, Any]) -> dict[str, Any]:
    """The template a golden was recorded from: the golden without its recorded additions."""
    authored = {key: value for key, value in golden.items() if key != "response"}
    for field in _RECORDED_FIELDS:
        if field in authored:
            authored[field] = [
                {key: value for key, value in entry.items() if key != "recorded"}
                for entry in authored[field]
            ]
    tags = [tag for tag in authored.pop("tags", []) if not tag.startswith("head:")]
    if tags:
        authored["tags"] = tags
    return authored


def stale_goldens(family: str) -> list[str]:
    """The family's template names whose manifest golden is missing or no longer matches."""
    goldens = {case["name"]: case for case in pilot_family.family_cases(family)}
    stale = []
    for path in sorted((pilot_family.V3_DIR / "templates").glob(f"{family}_*.json")):
        template = json.loads(path.read_text(encoding="utf-8"))
        golden = goldens.get(template["name"])
        if golden is None:
            stale.append(f"{template['name']}: no recorded golden")
        elif _authored(golden) != template:
            stale.append(f"{template['name']}: recorded from an older template")
    return stale
