"""Golden vectors for gcore's ports, regenerated from the Python functions they port.

`crates/gcore/tests/tool_error_text_vectors.rs` replays `error_text.json` natively. After a
deliberate change to the Python side, rewrite the fixture with
`uv run python -m tests.contracts.gw2.test_gw2_vectors`; the pin below then holds again.
"""

from __future__ import annotations

import json
from collections.abc import Callable, Sequence
from pathlib import Path

import pytest

from gobby.hooks import tool_error_tracker as tracker

REPO_ROOT = Path(__file__).resolve().parents[3]
FIXTURE_DIR = REPO_ROOT / "crates" / "gcore" / "tests" / "fixtures" / "gw2"
ERROR_TEXT_FIXTURE = FIXTURE_DIR / "error_text.json"
GENERATOR = "tests/contracts/gw2/test_gw2_vectors.py"

# A connection string in exception text: sanitize collapses controls and escapes leading
# Markdown, and it redacts nothing, so the credential survives (pinned on purpose).
DSN_TEXT = "postgresql://synthetic_user:synthetic-secret@db.invalid:5432/app connection refused"

ERROR_TEXT_SECTIONS = (
    "sanitize_record_text",
    "render_bounded_identity",
    "bounded_identity",
    "canonical_json",
    "extract_error_snippet",
)

# Non-ASCII characters are written as escapes so the source stays ASCII.
NBSP = "\xa0"
NEL = "\x85"
LINE_SEPARATOR = "\U00002028"
PARAGRAPH_SEPARATOR = "\U00002029"
IDEOGRAPHIC_SPACE = "\U00003000"
ZERO_WIDTH_SPACE = "\U0000200b"
COMBINING_ACUTE = "\U00000301"
E_ACUTE = "\xe9"
ROCKET = "\U0001f680"


def _nested_list(depth: int, leaf: object) -> object:
    value = leaf
    for _ in range(depth):
        value = [value]
    return value


def _nested_mapping(key: str, depth: int, leaf: object) -> object:
    value = leaf
    for _ in range(depth):
        value = {key: value}
    return value


SANITIZE_INPUTS: tuple[str, ...] = (
    "plain failure text",
    "  padded on both sides  ",
    "line one\nline two\r\nline three\tcolumn",
    "nul\x00and\x01units\x1fend",
    "del\x7fand c1\x9fend",
    NEL + "next line at the start",
    NBSP + "no-break spaces at the edges" + NBSP,
    LINE_SEPARATOR + "line and paragraph separators" + PARAGRAPH_SEPARATOR,
    IDEOGRAPHIC_SPACE + "ideographic spaces" + IDEOGRAPHIC_SPACE,
    ZERO_WIDTH_SPACE + "zero width is not whitespace" + ZERO_WIDTH_SPACE,
    "control run \x01\x02\x03 next to spaces",
    "\x1b[31mansi colored\x1b[0m",
    "# heading",
    "### three hashes",
    "#",
    "##",
    "  \n# hash after stripping",
    "\x01```fence after a control",
    "```code fence",
    "~~~tilde fence",
    "``two backticks",
    "~~two tildes",
    "text with # inside",
    "trailing hash #",
    f"e{COMBINING_ACUTE} combining, {E_ACUTE} precomposed, {ROCKET} rocket",
    DSN_TEXT,
    "",
    "\n\t\r",
    "\x1c\x1d\x1e\x1f",
)

RENDER_INPUTS: tuple[str, ...] = (
    "",
    "synthetic-server",
    "x" * 129,
    "x" * 130,
    "x" * 131,
    tracker.render_bounded_identity("x" * 131),
    ROCKET * 130,
    ROCKET * 131,
    E_ACUTE * 200,
    "a" * 500,
    "prefix " + E_ACUTE * 125 + " suffix",
)

BOUNDED_IDENTITY_INPUTS: tuple[str, ...] = (
    "synthetic-server/synthetic-tool",
    "  synthetic-server  ",
    "# synthetic-server/" + "y" * 200,
    "a\nb" * 80,
    "\x00" * 10,
    ROCKET * 131,
)

CANONICAL_JSON_INPUTS: tuple[object, ...] = (
    {"b": 1, "a": [True, False, None], "c": {"z": E_ACUTE, "y": 1.5}},
    12345678901234567890123,
    -98765432109876543210,
    [0.1, 1e100, -0.0, 1.0, 1e-7, 123456789.123, 2.5e-300, 1e16, 1e15],
    f"string with {E_ACUTE} and {ROCKET}",
    {"ctl": "\x01\x1f" + LINE_SEPARATOR + "\x7f", "quote": '"\\'},
    {"10": 1, "9": 2, "a b": 3, "A": 4, E_ACUTE: 5, "_": 6},
    [],
    {},
    None,
    True,
    _nested_list(15, [1, "s", None, True, 1.5, {}, []]),
    _nested_list(20, "deep"),
    _nested_mapping("k", 20, "deep"),
    _nested_mapping("k", 15, {"leaf": [0]}),
)

SNIPPET_INPUTS: tuple[object, ...] = (
    "plain string failure",
    "",
    "   ",
    "multi\nline string",
    {"error": "synthetic failure"},
    {"error": ""},
    {"error": {"message": "nested message"}},
    {"error": {"error": {"message": "deeper message"}}},
    {"error": {"code": 1}},
    {"error": {"message": ""}, "errors": "second key"},
    {"errors": "errors as a string"},
    {"errors": ["a", "b"]},
    {
        "isError": True,
        "content": [
            {"type": "text", "text": "first"},
            {"type": "image"},
            {"type": "text", "text": "second"},
        ],
    },
    {"is_error": True, "content": [{"text": "snake case flag"}]},
    {"isError": True, "content": []},
    {"isError": "true", "content": [{"text": "flag is not boolean"}]},
    {"isError": True, "content": "content is a string"},
    {"isError": True, "content": [{"text": 5}]},
    {"isError": False, "content": [{"text": "not an error"}]},
    {"tool_output": {"error": "from tool output"}},
    {"tool_response": "raw tool response text"},
    {"tool_result": {"isError": True, "content": [{"text": "from tool result"}]}},
    {"structuredContent": {"errors": {"message": "from structured content"}}},
    {"tool_output": "", "tool_response": "second wrapper"},
    {"result": {"error": "not a scanned key"}},
    _nested_mapping("tool_output", 10, {"error": "ten levels down"}),
    _nested_mapping("tool_output", 20, {"error": "past the depth cap"}),
    _nested_mapping("error", 20, "deep string"),
    ["list", "source"],
    42,
    1.5,
    None,
    True,
    {"error": "# heading failure"},
    {"error": "multi\nline\tfailure"},
    {"error": DSN_TEXT},
    {"b": 2, "a": {"z": [1, 2], "y": None}},
)


def _text_cases(inputs: Sequence[str], function: Callable[[str], str]) -> list[dict[str, str]]:
    return [{"input": value, "output": function(value)} for value in inputs]


def _json_cases(
    inputs: Sequence[object], function: Callable[[object], str]
) -> list[dict[str, str]]:
    cases = []
    for value in inputs:
        text = json.dumps(value, ensure_ascii=True)
        # The function sees exactly the value the native replay parses from `input_json`.
        cases.append({"input_json": text, "output": function(json.loads(text))})
    return cases


def build_error_text_vectors() -> dict[str, object]:
    """Compute every error-text vector from the Python functions."""
    return {
        "generator": GENERATOR,
        "sanitize_record_text": _text_cases(SANITIZE_INPUTS, tracker.sanitize_record_text),
        "render_bounded_identity": _text_cases(RENDER_INPUTS, tracker.render_bounded_identity),
        "bounded_identity": _text_cases(BOUNDED_IDENTITY_INPUTS, tracker._bounded_identity),
        "canonical_json": _json_cases(CANONICAL_JSON_INPUTS, tracker._canonical_json),
        "extract_error_snippet": _json_cases(SNIPPET_INPUTS, tracker.extract_error_snippet),
    }


def _render_fixture(vectors: dict[str, object]) -> str:
    return json.dumps(vectors, indent=2, ensure_ascii=True) + "\n"


def _committed_error_text() -> dict[str, object]:
    loaded = json.loads(ERROR_TEXT_FIXTURE.read_text(encoding="utf-8"))
    assert isinstance(loaded, dict)
    return loaded


def test_error_text_fixture_equals_python_regeneration() -> None:
    assert _committed_error_text() == build_error_text_vectors()


def test_error_text_fixture_text_is_the_canonical_rendering() -> None:
    assert ERROR_TEXT_FIXTURE.read_text(encoding="utf-8") == _render_fixture(
        build_error_text_vectors()
    )


@pytest.mark.parametrize("section", ERROR_TEXT_SECTIONS)
def test_each_error_text_section_has_a_nonempty_expected_output(section: str) -> None:
    cases = _committed_error_text()[section]
    assert isinstance(cases, list)
    assert any(case["output"] for case in cases)


def test_sanitize_keeps_a_dsn_unredacted() -> None:
    assert tracker.sanitize_record_text(DSN_TEXT) == DSN_TEXT
    sanitize_cases = _committed_error_text()["sanitize_record_text"]
    assert isinstance(sanitize_cases, list)
    assert {"input": DSN_TEXT, "output": DSN_TEXT} in sanitize_cases


def main() -> None:
    """Rewrite the committed fixture from the Python functions."""
    FIXTURE_DIR.mkdir(parents=True, exist_ok=True)
    ERROR_TEXT_FIXTURE.write_text(_render_fixture(build_error_text_vectors()), encoding="utf-8")


if __name__ == "__main__":
    main()
