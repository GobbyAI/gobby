"""Contract document scans preserve strings and structure at arbitrary depth."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

from tests.contracts import pilot_family, pilot_scan

DEPTH = max(1842, sys.getrecursionlimit() + 10)
NAME = "synthetic-depth-probe"


def _nested_lists(leaf: object) -> object:
    node = leaf
    for _ in range(DEPTH):
        node = [node]
    return node


def test_decoded_strings_visits_deep_json_text() -> None:
    text = "[" * DEPTH + f'"{NAME}"' + "]" * DEPTH

    assert list(pilot_family._decoded_strings({"text": text})) == ["text", NAME]


def test_decoded_strings_visits_deep_decoded_structure() -> None:
    assert list(pilot_family._decoded_strings(_nested_lists(NAME))) == [NAME]


def test_decoded_strings_preserves_depth_first_emission_order() -> None:
    document = {"top": ["first", '{"inner":["second", "third"]}'], 7: ("last",)}

    assert list(pilot_family._decoded_strings(document)) == [
        "top",
        "first",
        "inner",
        "second",
        "third",
        "7",
        "last",
    ]


def test_decoded_strings_descends_an_aliased_cycle_once() -> None:
    shared: list[object] = [NAME]
    shared.append(shared)

    assert list(pilot_family._decoded_strings({"first": shared, "again": shared})) == [
        "first",
        NAME,
        "again",
    ]


def test_decoded_strings_emits_malformed_json_verbatim() -> None:
    malformed = '{"missing":'

    assert list(pilot_family._decoded_strings({"text": malformed})) == ["text", malformed]


def test_referenced_yaml_visits_deep_decoded_structure(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    reference = tmp_path / "synthetic.yaml"
    reference.touch()
    monkeypatch.setattr(pilot_family, "V3_DIR", tmp_path)

    assert list(pilot_family._referenced_yaml(_nested_lists(reference.name))) == [reference]


def test_blank_discovery_text_visits_deep_decoded_structure() -> None:
    original = _nested_lists({"description": "blank this", "name": NAME})

    blanked = pilot_family._blank_discovery_text(original)

    for _ in range(DEPTH):
        blanked = blanked[0]
    assert blanked == {"description": "", "name": NAME}


def test_blank_text_content_visits_deep_json_text() -> None:
    text = "[" * DEPTH + '{"description":"blank this"}' + "]" * DEPTH
    expected = "[" * DEPTH + '{"description": ""}' + "]" * DEPTH

    assert pilot_family._blank_text_content({"text": text}) == {"text": expected}


def test_proof_strings_preserves_deep_json_pointers() -> None:
    document = _nested_lists({"a/b~c": NAME})
    pointer = "/0" * DEPTH + "/a~1b~0c"

    assert list(pilot_scan._strings(document)) == [(pointer, "a/b~c", True), (pointer, NAME, False)]
