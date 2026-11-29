"""Synthetic pilot cases and a corpus loader shared by the pilot format test modules."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from tests.contracts import corpus_v3
from tests.contracts.http_corpus import CorpusError

FAMILY = "pilot_probe"
PILOT_KEYS = ("target", "daemon", "group", "tags")


def _case(name: str, **extra: Any) -> dict[str, Any]:
    """A minimal valid http case; pilot keys go right after ``credential``."""
    case: dict[str, Any] = {
        "schema_version": 3,
        "name": name,
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": extra.pop("credential", "operator"),
    }
    for key in PILOT_KEYS:
        if key in extra:
            case[key] = extra.pop(key)
    case.update(
        {
            "ledger_key": "HTTP GET /api/auth/status",
            "request": {
                "method": "GET",
                "path": "/api/auth/status",
                "query": {},
                "headers": {},
                "body": None,
            },
            "response": {
                "status": 200,
                "headers": {"content-type": "application/json"},
                "body": {},
            },
            **extra,
            "mask": [],
        }
    )
    return case


def _load(root: Path, cases: list[dict[str, Any]], **manifest: Any) -> list[dict[str, Any]] | str:
    """Write a corpus and load it; a refusal is returned as its message."""
    root.mkdir(parents=True, exist_ok=True)
    for case in cases:
        (root / f"{case['name']}.json").write_text(json.dumps(case))
    document = {
        "schema_version": 3,
        "cases": [f"{case['name']}.json" for case in cases],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        **manifest,
    }
    (root / "manifest.json").write_text(json.dumps(document))
    try:
        return corpus_v3.load_cases(root)
    except CorpusError as error:
        return str(error)


def _loads(root: Path, cases: list[dict[str, Any]], what: str, **manifest: Any) -> None:
    loaded = _load(root, cases, **manifest)
    assert isinstance(loaded, list), f"{what} is refused: {loaded}"


def _refused(root: Path, cases: list[dict[str, Any]], what: str, **manifest: Any) -> None:
    assert isinstance(_load(root, cases, **manifest), str), f"{what} is accepted"
