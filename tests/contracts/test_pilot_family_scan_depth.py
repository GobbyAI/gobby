"""Contract document scans preserve strings and structure at arbitrary depth."""

from __future__ import annotations

import json
import sys
from collections.abc import Callable
from itertools import islice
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

    strings = pilot_family._decoded_strings({"first": shared, "again": shared})

    assert list(islice(strings, 10)) == ["first", NAME, "again"]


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


def test_proof_strings_preserves_mapping_sibling_order() -> None:
    assert list(pilot_scan._strings({"a": "x", "b": "y"})) == [
        ("/a", "a", True),
        ("/a", "x", False),
        ("/b", "b", True),
        ("/b", "y", False),
    ]


def test_proof_strings_preserves_list_sibling_order() -> None:
    assert list(pilot_scan._strings({"l": ["p", "q"]})) == [
        ("/l", "l", True),
        ("/l/0", "p", False),
        ("/l/1", "q", False),
    ]


def test_blank_discovery_text_preserves_mapping_order() -> None:
    document = {"name": "n1", "brief": "b", "description": "d", "zeta": 1}

    assert list(pilot_family._blank_discovery_text(document)) == [
        "name",
        "brief",
        "description",
        "zeta",
    ]


def test_blank_text_content_preserves_mapping_order() -> None:
    document = {"name": "n1", "brief": "b", "description": "d", "zeta": 1}
    expected = '{"name": "n1", "brief": "", "description": "", "zeta": 1}'

    assert pilot_family._blank_text_content({"text": json.dumps(document)}) == {"text": expected}


def test_referenced_yaml_preserves_sibling_order(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    first = tmp_path / "first.yaml"
    second = tmp_path / "second.yml"
    first.touch()
    second.touch()
    monkeypatch.setattr(pilot_family, "V3_DIR", tmp_path)

    assert list(pilot_family._referenced_yaml({"a": first.name, "b": second.name})) == [
        first,
        second,
    ]


def test_walkers_revisit_shared_containers(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    reference = tmp_path / "synthetic.yaml"
    reference.touch()
    monkeypatch.setattr(pilot_family, "V3_DIR", tmp_path)
    shared = [reference.name]
    document = [shared, shared]

    assert list(pilot_family._referenced_yaml(document)) == [reference, reference]
    assert pilot_family._blank_discovery_text(document) == [[reference.name], [reference.name]]
    assert list(pilot_scan._strings(document)) == [
        ("/0/0", reference.name, False),
        ("/1/0", reference.name, False),
    ]


@pytest.mark.timeout(0.25, method="signal")
@pytest.mark.parametrize(
    "scan",
    [
        pytest.param(lambda node: list(pilot_family._referenced_yaml(node)), id="referenced_yaml"),
        pytest.param(pilot_family._blank_discovery_text, id="blank_discovery_text"),
        pytest.param(lambda node: list(pilot_scan._strings(node)), id="strings"),
    ],
)
@pytest.mark.parametrize("kind", ["list", "dict"])
def test_walkers_reject_cycles(scan: Callable[[object], object], kind: str) -> None:
    sequence: list[object] = []
    sequence.append(sequence)
    mapping: dict[str, object] = {}
    mapping["k"] = mapping
    document = sequence if kind == "list" else mapping

    with pytest.raises(ValueError, match="cyclic container"):
        scan(document)
