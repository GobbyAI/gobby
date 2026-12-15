"""Known-bad registry of the config documents: what Python's YAML 1.1 reading gets wrong.

Each row of ``config_known_bad.json`` holds a YAML text, the value PyYAML gives
(``python_observed``), the YAML 1.2 value Rust gives (``correct``) and a control text both
read alike. ``crates/gruntime/tests/yaml12.rs`` asserts ``correct`` and the controls.

``correct`` is a JSON value, ``{"error": message}`` or ``{"nonStringKey": key}``. A Python
value JSON cannot hold is ``{"$python": repr}``, and an exception ``{"$raised": name}``.

Run this file as a script to fill in or refresh every field but ``input`` and ``correct``.
"""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
from typing import TypedDict

import yaml

REGISTRY_PATH = Path(__file__).resolve().parent / "config_known_bad.json"
REF = "#25968"
# What ``ConfigDocumentsService._prepare`` reads an imported document with.
ENTRY = "yaml.safe_load"
FIELD = "result"


class Control(TypedDict):
    input: str
    python_observed: object


class Row(TypedDict):
    id: str
    ref: str
    entry: str
    input: str
    field: str
    python_observed: object
    correct: object
    control: Control
    dependent_paths: list[str]


class Registry(TypedDict):
    schema_version: int
    rows: list[Row]


def _registry() -> Registry:
    registry: Registry = json.loads(REGISTRY_PATH.read_text(encoding="utf-8"))
    return registry


def _row_id(text: str) -> str:
    """The digest ``rules_known_bad.json`` uses, for a row with no input form."""
    digest = hashlib.sha256("\0".join([ENTRY, "", text, FIELD]).encode()).hexdigest()
    return f"known-bad-{digest[:12]}"


def _observed(text: str) -> object:
    try:
        value: object = yaml.safe_load(text)
    except Exception as exc:
        return {"$raised": type(exc).__name__}
    try:
        same = json.loads(json.dumps(value)) == value
    except TypeError:
        same = False
    return value if same else {"$python": repr(value)}


def _recorded(text: str, correct: object, control: str) -> Row:
    return {
        "id": _row_id(text),
        "ref": REF,
        "entry": ENTRY,
        "input": text,
        "field": FIELD,
        "python_observed": _observed(text),
        "correct": correct,
        "control": {"input": control, "python_observed": _observed(control)},
        "dependent_paths": [],
    }


def test_config_known_bad_python_observed() -> None:
    registry = _registry()
    assert registry["schema_version"] == 1
    rows = registry["rows"]
    assert rows, "the registry holds no rows"
    assert len({row["id"] for row in rows}) == len(rows), "row ids repeat"
    for row in rows:
        expected = _recorded(row["input"], row["correct"], row["control"]["input"])
        # JSON text, because Python's ``1 == 1.0 == True``.
        assert json.dumps(row) == json.dumps(expected), f"{row['input']!r} changed in Python"
        assert json.dumps(row["python_observed"]) != json.dumps(row["correct"]), (
            f"{row['input']!r}: Python now reads it correctly, so the row retires"
        )


def _record() -> None:
    registry = _registry()
    registry["rows"] = [
        _recorded(row["input"], row["correct"], row["control"]["input"]) for row in registry["rows"]
    ]
    text = json.dumps(registry, indent=2, ensure_ascii=False)
    REGISTRY_PATH.write_text(text + "\n", encoding="utf-8")


if __name__ == "__main__":
    _record()
