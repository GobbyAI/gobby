"""Python's per-key validation answers, recorded for gruntime's ``validate_value``.

``crates/gruntime/tests/fixtures/config_validation_corpus.json`` holds what
``ConfigMutations._validate_value`` stores or refuses for every function-free
per-key schema (validator ports add their own cases), plus the
``json.loads``/``json.dumps``, ``float.__repr__`` and ``==`` vectors gruntime's
``json.rs`` reproduces. ``casefold_python.json`` holds ``str.casefold`` for every
code point it changes. Running this file regenerates both from the product code
with no edit; the tests compare the checked-in bytes.

Python's validation message is ``str(ValidationError)``. gruntime answers the
``ConfigMutations._validation_detail`` form instead; those cases carry the
parity-waiver id that names the difference.
"""

from __future__ import annotations

import json
import math
import platform
import sys
import unicodedata
from dataclasses import dataclass
from pathlib import Path
from typing import cast

import pydantic
import pydantic_core
import pytest
from pydantic import TypeAdapter, ValidationError
from pydantic_core import to_jsonable_python

from gobby.config.registry import (
    CONFIG_REGISTRY,
    ConfigFieldSpec,
    ConfigPatternSpec,
    RegistrySpec,
    UnknownConfigKeyError,
)
from gobby.storage.config_mutations import ConfigMutations, ConfigValidationError

pytestmark = pytest.mark.unit

REPOSITORY_ROOT = Path(__file__).resolve().parents[2]
FIXTURES = REPOSITORY_ROOT / "crates" / "gruntime" / "tests" / "fixtures"
CORPUS_PATH = FIXTURES / "config_validation_corpus.json"
CASEFOLD_PATH = FIXTURES / "casefold_python.json"
DETAIL_WAIVER = "a1-config.patch.validation-detail"
PROBE_SEGMENT = "probe"
BRANCHES = {"json-or-python": "json_schema", "lax-or-strict": "strict_schema"}
SKIPPED_NODE_KEYS = frozenset({"metadata", "serialization", "config", "function"})
FINGERPRINT_SKIPPED_KEYS = frozenset({"metadata", "serialization", "ref", "schema_ref", "cls"})
GENERIC_PROBES = (
    "null",
    "true",
    "false",
    "0",
    "1",
    "-1",
    "1.5",
    "0.0",
    "18446744073709551616",
    '""',
    '"x"',
    '"\\u00df"',
    "[]",
    '["x"]',
    "[1]",
    "{}",
    '{"a": 1}',
    '{"a": "x"}',
)
REPEAT_PROBES = ("null",)
NON_FINITE_PROBE = "1e400"
# D18 known-bad rows: code points ICU4X 2.1's Unicode 17.0 data folds and Python's
# Unicode 16.0 tables leave unassigned, measured by gruntime's casefold test.
CASEFOLD_D18 = (
    *(f"{code:X}" for code in range(0x16EA0, 0x16EB9)),
    *("A7CE", "A7D2", "A7D4"),
)
JSON_TEXTS = (
    '{"b": 1, "a": 2}',
    '{"a": 1, "b": 2, "a": 3}',
    "-0",
    "-0.0",
    "123456789012345678901234567890",
    "-123456789012345678901234567890",
    "1E2",
    "1e-7",
    "0.1",
    "1e22",
    '"\\u00e9\\n\\t\\"\\\\\\u0001\\u007f"',
    '"\\ud83d\\ude00"',
    '"é\U0001f600"',
    '[1, 1.0, true, null, "x", {"k": []}]',
)
NATIVE_REJECTED_JSON = ("NaN", "Infinity", "-Infinity", '"\\ud800"', '["\\udfff"]')
FLOAT_REPR_TEXTS = (
    "1.0",
    "0.1",
    "-0.0",
    "1e16",
    "1e15",
    "1e22",
    "1.1805916207174113e+21",
    "1e-4",
    "1e-5",
    "5e-324",
    "1.7976931348623157e308",
    "123456789012345678.0",
    "0.30000000000000004",
)
PY_EQ_PAIRS = (
    ("1", "1.0"),
    ("true", "1"),
    ("false", "0"),
    ("0", "-0.0"),
    ("[1]", "[1.0]"),
    ('{"a": 1, "b": 2}', '{"b": 2, "a": 1}'),
    ('"1"', "1"),
    ("null", "false"),
    ("1e400", "1e400"),
    ("[true]", "[1]"),
    ("18446744073709551616", "1.8446744073709552e19"),
    ("18446744073709551617", "1.8446744073709552e19"),
    ('{"a": [1, {"b": null}]}', '{"a": [1.0, {"b": null}]}'),
    ("[1, 2]", "[2, 1]"),
)


@dataclass(frozen=True)
class ProbeKey:
    """One concrete storage key with the annotation and default it validates."""

    key: str
    annotation: object
    owner: RegistrySpec | ConfigFieldSpec


def _children(node: object) -> list[dict[str, object]]:
    """Every schema node under ``node``, following pydantic's JSON-strict branches."""
    found: list[dict[str, object]] = []
    stack: list[object] = [node]
    while stack:
        current = stack.pop()
        if isinstance(current, list):
            stack.extend(reversed(cast(list[object], current)))
            continue
        if not isinstance(current, dict):
            continue
        mapping = cast(dict[str, object], current)
        kind = mapping.get("type")
        if isinstance(kind, str) and kind in BRANCHES:
            stack.append(mapping[BRANCHES[kind]])
            continue
        found.append(mapping)
        stack.extend(
            reversed([value for name, value in mapping.items() if name not in SKIPPED_NODE_KEYS])
        )
    return found


def _calls_a_function(schema: object) -> bool:
    return any(str(node.get("type", "")).startswith("function-") for node in _children(schema))


def _bound_probes(node: dict[str, object]) -> list[str]:
    probes: list[str] = []
    for bound in ("ge", "gt", "le", "lt"):
        value = node.get(bound)
        if isinstance(value, bool) or not isinstance(value, int | float):
            continue
        step = 1 if node.get("type") == "int" else 0.5
        probes.extend(json.dumps(candidate) for candidate in (value - step, value, value + step))
        if node.get("type") == "float":
            probes.append(json.dumps(int(value)))
    return probes


def _choice_probes(node: dict[str, object]) -> list[str]:
    kind = node.get("type")
    if kind == "literal":
        expected = cast(list[object], node["expected"])
        return [*(json.dumps(item) for item in expected), json.dumps("bogus")]
    if kind == "enum":
        members = cast(list[object], node["members"])
        values = [getattr(member, "value", member) for member in members]
        return [*(json.dumps(value) for value in values), json.dumps("bogus")]
    if kind == "str":
        probes: list[str] = []
        min_length = node.get("min_length")
        if isinstance(min_length, int):
            probes.extend(json.dumps("a" * n) for n in (max(min_length - 1, 0), min_length))
        if node.get("pattern") is not None:
            probes.extend(json.dumps(text) for text in ("a/b", "ab", "a\\b"))
        return probes
    return []


def _schema_probes(schema: object) -> list[str]:
    """Boundary probes from the constraints and choices the schema names."""
    return [
        probe
        for node in _children(schema)
        for probe in (*_bound_probes(node), *_choice_probes(node))
    ]


def _fingerprint(schema: object) -> object:
    if isinstance(schema, dict):
        return {
            name: _fingerprint(value)
            for name, value in cast(dict[str, object], schema).items()
            if name not in FINGERPRINT_SKIPPED_KEYS
        }
    if isinstance(schema, list):
        return [_fingerprint(value) for value in cast(list[object], schema)]
    return schema


def _concrete(pattern: str, field: str) -> str:
    return ".".join(
        field if part == "{field}" else PROBE_SEGMENT if part.startswith("{") else part
        for part in pattern.split(".")
    )


def _probe_keys(spec: RegistrySpec) -> list[ProbeKey]:
    if not isinstance(spec, ConfigPatternSpec):
        return [ProbeKey(spec.key, spec.annotation, spec)]
    if not spec.field_specs:
        return [ProbeKey(_concrete(spec.pattern, PROBE_SEGMENT), spec.annotation, spec)]
    return [
        ProbeKey(_concrete(spec.pattern, field.name), field.annotation, field)
        for field in spec.field_specs
    ]


def _function_free_keys() -> list[ProbeKey]:
    return [
        probe
        for spec in CONFIG_REGISTRY.specs
        for probe in _probe_keys(spec)
        if not _calls_a_function(TypeAdapter(probe.annotation).core_schema)
    ]


def _answer(key: str, text: str) -> dict[str, object]:
    spec = CONFIG_REGISTRY.resolve(key)
    case: dict[str, object] = {"key": key, "input": text}
    try:
        stored = ConfigMutations._validate_value(spec, key, json.loads(text))
    except ConfigValidationError as exc:
        cause = exc.__cause__
        if isinstance(cause, ValidationError):
            prefix = f"Invalid value for configuration key {key!r}: "
            case["error"] = prefix + ConfigMutations._validation_detail(cause)
            case["waiver"] = DETAIL_WAIVER
        else:
            case["error"] = str(exc)
        return case
    case["stored"] = json.dumps(stored)
    return case


def _key_cases(probe: ProbeKey, seen: set[str]) -> list[dict[str, object]]:
    schema = TypeAdapter(probe.annotation).core_schema
    texts: list[str] = []
    if probe.owner.has_default:
        texts.append(json.dumps(to_jsonable_python(probe.owner.default)))
    fingerprint = repr(_fingerprint(schema))
    if fingerprint in seen:
        texts.extend(REPEAT_PROBES)
    else:
        seen.add(fingerprint)
        texts.extend((*GENERIC_PROBES, *_schema_probes(schema), NON_FINITE_PROBE))
    return [_answer(probe.key, text) for text in dict.fromkeys(texts)]


def _unsupported_field_cases() -> list[dict[str, object]]:
    cases: list[dict[str, object]] = []
    for spec in CONFIG_REGISTRY.pattern_specs:
        if not spec.field_specs:
            continue
        try:
            cases.append(_answer(_concrete(spec.pattern, "nofield"), '"x"'))
        except UnknownConfigKeyError:
            continue
    return cases


def _floats(value: object) -> list[float]:
    if isinstance(value, float):
        return [value]
    if isinstance(value, list):
        return [item for entry in cast(list[object], value) for item in _floats(entry)]
    if isinstance(value, dict):
        entries = cast(dict[str, object], value).values()
        return [item for entry in entries for item in _floats(entry)]
    return []


def _json_vectors() -> dict[str, object]:
    round_trip = [{"text": text, "dumps": json.dumps(json.loads(text))} for text in JSON_TEXTS]
    assert all(math.isfinite(value) for text in JSON_TEXTS for value in _floats(json.loads(text)))
    return {
        "roundTrip": round_trip,
        "nativeRejects": list(NATIVE_REJECTED_JSON),
        "floatRepr": [{"text": text, "repr": repr(float(text))} for text in FLOAT_REPR_TEXTS],
        "pyEq": [
            {"left": left, "right": right, "equal": json.loads(left) == json.loads(right)}
            for left, right in PY_EQ_PAIRS
        ],
    }


def build_corpus() -> dict[str, object]:
    seen: set[str] = set()
    cases = [case for probe in _function_free_keys() for case in _key_cases(probe, seen)]
    return {
        "version": 1,
        "pydantic": pydantic.VERSION,
        "pydanticCore": pydantic_core.__version__,
        "cases": [*cases, *_unsupported_field_cases()],
        "json": _json_vectors(),
    }


def build_casefold() -> dict[str, object]:
    folds = {
        f"{code:04X}": chr(code).casefold()
        for code in range(sys.maxunicode + 1)
        if not 0xD800 <= code <= 0xDFFF and chr(code).casefold() != chr(code)
    }
    return {
        "version": 1,
        "python": platform.python_version(),
        "unidata": unicodedata.unidata_version,
        "folds": folds,
        "d18": list(CASEFOLD_D18),
    }


def render(document: dict[str, object]) -> bytes:
    return f"{json.dumps(document, ensure_ascii=False, indent=2)}\n".encode()


def render_corpus(corpus: dict[str, object]) -> bytes:
    """One compact case per line keeps the corpus small and its diffs line-scoped."""
    cases = cast(list[dict[str, object]], corpus["cases"])
    header = {name: value for name, value in corpus.items() if name != "cases"}
    lines = ",\n".join(json.dumps(case, ensure_ascii=False) for case in cases)
    head = json.dumps(header, ensure_ascii=False, indent=2)
    return f'{head[:-2]},\n  "cases": [\n{lines}\n  ]\n}}\n'.encode()


def test_checked_in_corpus_matches_python() -> None:
    assert CORPUS_PATH.read_bytes() == render_corpus(build_corpus())


def test_checked_in_casefold_matches_python() -> None:
    assert CASEFOLD_PATH.read_bytes() == render(build_casefold())


def test_casefold_d18_rows_are_unassigned_in_python() -> None:
    categories = {unicodedata.category(chr(int(code, 16))) for code in CASEFOLD_D18}
    assert categories == {"Cn"}
    assert not set(CASEFOLD_D18) & set(cast(dict[str, str], build_casefold()["folds"]))


def test_corpus_covers_every_function_free_key() -> None:
    cases = cast(list[dict[str, object]], build_corpus()["cases"])
    keys = {case["key"] for case in cases}
    assert {probe.key for probe in _function_free_keys()} <= keys
    assert any("stored" in case for case in cases)
    assert any(case.get("waiver") == DETAIL_WAIVER for case in cases)
    assert any("non-finite" in str(case.get("error")) for case in cases)


def main() -> None:
    FIXTURES.mkdir(parents=True, exist_ok=True)
    CORPUS_PATH.write_bytes(render_corpus(build_corpus()))
    CASEFOLD_PATH.write_bytes(render(build_casefold()))


if __name__ == "__main__":
    main()
