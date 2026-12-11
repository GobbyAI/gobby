"""Record the Python writer's bytes for the native config YAML emitter tests."""

from __future__ import annotations

import json
from pathlib import Path

import pytest
import yaml

pytestmark = pytest.mark.unit

FIXTURES = Path(__file__).resolve().parents[2] / "crates/gruntime/tests/fixtures"

TREES: dict[str, object] = {
    "empty-map": {},
    "empty-list": [],
    "empty-string": "",
    "root-plain": "config export",
    "root-null": None,
    "root-bool": False,
    "nested-collections": {"a": [{"b": [[], {}, [1, 2], {"c": [3]}]}, [[4], [5]]]},
    "ordered-keys": {"🦉": 1, "é": 2, "z": 3, "a": 4, "中": 5, "A": 6, "": 7},
    "spaces-and-breaks": [
        " leading",
        "trailing ",
        "\nleading break",
        "trailing break\n",
        "\n",
        "first\nsecond\n\nthird",
        "space before \nbreak",
        "space after\n break",
        "tab\tinside",
        "carriage\r\nreturn",
    ],
    "quotes-and-indicators": [
        "'start and double\" inside",
        "\"start and single' inside",
        "a:b",
        "a: b",
        "a#b",
        "a #b",
        "x[y]{z},?",
        "?x",
        ":x",
        "-x",
        *[f"{prefix} text" for prefix in "#,[]{}&*!|>%@`?:-"],
        "---prefix",
        "...prefix",
    ],
    "escaped-characters": '\x00\x01\x07\x08\t\n\x0b\x0c\r\x1b\x7f\x85\xa0é中\u2028\u2029\ufeff🦉\\"',
    "simple-key-boundary": {"x" * 122: "simple", "y" * 123: "explicit"},
    "long-explicit-keys": {"first\nsecond": [1, 2], "é" * 123: "value", ("a " * 70).strip(): []},
    "numbers": [0, 42, -42, 2**128, -(2**128), 1.0, -0.0, 1e-7, 1e-5, 1e17, -2.5e21],
}

FLOATS = {"inf": float("inf"), "-inf": float("-inf"), "nan": float("nan")}


def _long_strings() -> dict[str, object]:
    cases: dict[str, object] = {}
    for label, prefix in (("plain", ""), ("single", "# "), ("double", "é ")):
        for size in (70, 74, 75, 76, 84):
            text = f"{prefix}{'a' * size} one two"
            cases[f"width-{label}-{size}"] = {
                "text": text,
                "nested": {"one": {"two": {"three": {"text": text}}}},
            }
    cases["width-space-runs"] = ["x" * 85 + "  two spaces", "# " + "x" * 85 + " last "]
    cases["width-escape-runs"] = {"é" * 81: "🦉" * 81, "text": "é" * 40 + "  end"}
    return cases


def _edge_strings() -> list[str]:
    words = ("yes", "no", "true", "false", "on", "off", "null", "y", "n")
    case_forms = [form for word in words for form in (word, word.capitalize(), word.upper())]
    return [
        *dict.fromkeys(case_forms),
        "",
        "~",
        "=",
        "<<",
        "tRuE",
        "nUlL",
        "0xFE",
        "-0xA",
        "0X14",
        "0o17",
        "+0o17",
        "0O17",
        "0b101",
        "+0b10_01",
        "1_000",
        "0_7",
        "12:34",
        "-2:59:01",
        "1:23.5",
        "1:61",
        "0",
        "+0",
        "-0",
        "0127",
        "-0127",
        "+007",
        "008",
        "-008",
        "0012.5",
        "12",
        "+12",
        "-.5",
        ".5",
        "1.",
        "-0.5",
        "1e5",
        "1.5e5",
        ".5e3",
        "1E+5",
        "1e-5",
        "1.0e+5",
        "1.e-5",
        ".inf",
        "+.Inf",
        "-.INF",
        ".nan",
        ".NaN",
        ".NAN",
        "1999-12-31",
        "2000-01-01T12:34:56Z",
        "2000-1-1t1:02:03.5-05:00",
        "2000-1-1 1:02:03 +1",
        "2000-1-1",
    ]


def _dump(tree: object) -> str:
    return yaml.safe_dump(tree, default_flow_style=False, sort_keys=True)


def build_exports() -> list[dict[str, object]]:
    rows = [
        {"case": label, "tree": tree, "yaml": _dump(tree)}
        for label, tree in (TREES | _long_strings()).items()
    ]
    rows.extend(
        {"case": f"float-{label}", "float": label, "yaml": _dump(number)}
        for label, number in FLOATS.items()
    )
    return rows


def build_edges() -> list[dict[str, object]]:
    rows: list[dict[str, object]] = []
    for text in _edge_strings():
        as_key = {text: "marker"}
        as_value = {"slot": text}
        key_yaml, value_yaml = _dump(as_key), _dump(as_value)
        assert yaml.safe_load(key_yaml) == as_key
        assert yaml.safe_load(value_yaml) == as_value
        rows.append({"text": text, "key_yaml": key_yaml, "value_yaml": value_yaml})
    return rows


def render(rows: list[dict[str, object]]) -> bytes:
    """Keep each case on one line and escape control characters in the JSON."""
    lines = ",\n".join(json.dumps(row, allow_nan=False) for row in rows)
    return f"[\n{lines}\n]\n".encode()


def test_export_vectors_match_python() -> None:
    assert (FIXTURES / "yaml_export_vectors.json").read_bytes() == render(build_exports())


def test_resolver_edges_match_python() -> None:
    assert (FIXTURES / "yaml_resolver_edges.json").read_bytes() == render(build_edges())


if __name__ == "__main__":
    (FIXTURES / "yaml_export_vectors.json").write_bytes(render(build_exports()))
    (FIXTURES / "yaml_resolver_edges.json").write_bytes(render(build_edges()))
