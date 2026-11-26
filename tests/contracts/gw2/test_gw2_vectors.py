"""Golden vectors for gcore's ports, regenerated from the Python functions they port.

`crates/gcore/tests/tool_error_text_vectors.rs` replays `error_text.json` natively, and
`crates/gcore/tests/tool_results_offload.rs` replays `offload.json`. After a deliberate
change to the Python side, rewrite the fixtures with
`uv run python -m tests.contracts.gw2.test_gw2_vectors`; the pins below then hold again.
"""

from __future__ import annotations

import asyncio
import json
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any, cast
from unittest.mock import MagicMock, patch

import pytest
from mcp.types import CallToolResult, ImageContent, TextContent

from gobby.config.features import ToolResultOffloadConfig
from gobby.hooks import tool_error_tracker as tracker
from gobby.hooks.tool_outcomes import ToolOutcomeStatus, classify_raw_tool_result
from gobby.mcp_proxy.services import result_offload
from gobby.search.keyword import SearchHit
from gobby.storage.hub.protocol import HubDatabase
from gobby.storage.tool_results import ToolResultStore

REPO_ROOT = Path(__file__).resolve().parents[3]
FIXTURE_DIR = REPO_ROOT / "crates" / "gcore" / "tests" / "fixtures" / "gw2"
ERROR_TEXT_FIXTURE = FIXTURE_DIR / "error_text.json"
OFFLOAD_FIXTURE = FIXTURE_DIR / "offload.json"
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
ELLIPSIS = "\U00002026"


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


# Offload vectors: each case runs through Python's real `ToolResultOffloader.maybe_offload`,
# with the store, database and BM25 backend replaced by scripted fakes, so the decision and
# every envelope are Python's own answer for the case.

OFFLOAD_SESSION_ID = "synthetic-session"
OFFLOAD_PROJECT_ID = "22222222-2222-2222-2222-222222222222"
OFFLOAD_RESULT_ID = "11111111-1111-1111-1111-111111111111"
OFFLOAD_INTENT = "synthetic needle"
SERVER = "synthetic-server"
TOOL = "synthetic_tool"
# One past the base threshold, so a plain payload of this size is stored.
OVER = 2_600
HANDOFF_SERVER = "gobby-sessions"
HANDOFF_TOOL = "get_handoff"
HANDOFF_INLINE_CHARS = 12_000

_BASE_CONFIG: dict[str, Any] = {
    "enabled": True,
    "threshold_chars": 2_500,
    "max_envelope_chars": 2_000,
    "preview_chars": 400,
    "chunk_chars": 500,
    "max_stored_chars": 10_000,
    "intent_match_limit": 5,
    "retention_days": 9,
    "exempt_tools": ["synthetic-safe/small_*", "synthetic-glob/tool_?", "synthetic-set/[ab]_tool"],
}
OFFLOAD_CONFIGS: dict[str, dict[str, Any]] = {
    "base": _BASE_CONFIG,
    "disabled": {**_BASE_CONFIG, "enabled": False},
    "no_matches": {**_BASE_CONFIG, "intent_match_limit": 0},
    "wide_preview": {**_BASE_CONFIG, "preview_chars": 2_000},
    "handoff": {**_BASE_CONFIG, "max_stored_chars": 20_000},
}


@dataclass(frozen=True)
class OffloadCase:
    group: str
    name: str
    result: object
    config: str = "base"
    server: str = SERVER
    tool: str = TOOL
    intent: str | None = None
    project_id: str | None = OFFLOAD_PROJECT_ID
    store_fails: bool = False
    search_fails: bool = False
    hits: tuple[tuple[str, float], ...] = ()
    rows: tuple[dict[str, object], ...] = ()


def _text_result(*texts: str) -> CallToolResult:
    return CallToolResult(content=[TextContent(type="text", text=text) for text in texts])


def _padded(**fields: object) -> dict[str, object]:
    return {**fields, "padding": "p" * OVER}


def _rows(count: int, content: str) -> tuple[dict[str, object], ...]:
    return tuple(
        {
            "ordinal": index,
            "start_offset": index * 500,
            "end_offset": (index + 1) * 500,
            "content": content,
        }
        for index in range(count)
    )


def _mandatory_exemption_cases() -> list[OffloadCase]:
    cases = []
    for index, pattern in enumerate(result_offload._MANDATORY_EXEMPT_TOOLS):
        server, tool = pattern.split("/", 1)
        cases.append(
            OffloadCase(
                "mandatory_exemption",
                f"mandatory_pattern_{index}_stays_inline",
                _padded(),
                server=server,
                tool=tool.replace("*", "synthetic/nested"),
            )
        )
    server, tool = result_offload._MANDATORY_EXEMPT_TOOLS[0].split("/", 1)
    cases.append(
        OffloadCase(
            "mandatory_exemption",
            "mandatory_near_miss_stores",
            _padded(),
            server=server,
            tool=tool + "_synthetic",
        )
    )
    return cases


def _decision_cases() -> list[OffloadCase]:
    return [
        OffloadCase("disabled", "disabled_stays_inline", _padded(), config="disabled"),
        OffloadCase("disabled", "enabled_control_stores", _padded()),
        *_mandatory_exemption_cases(),
        OffloadCase(
            "configured_exemption",
            "star_pattern",
            _padded(),
            server="synthetic-safe",
            tool="small_tool",
        ),
        OffloadCase(
            "configured_exemption",
            "star_matches_empty",
            _padded(),
            server="synthetic-safe",
            tool="small_",
        ),
        OffloadCase(
            "configured_exemption",
            "question_mark_one_char",
            _padded(),
            server="synthetic-glob",
            tool="tool_1",
        ),
        OffloadCase(
            "configured_exemption",
            "question_mark_two_chars_stores",
            _padded(),
            server="synthetic-glob",
            tool="tool_12",
        ),
        OffloadCase(
            "configured_exemption",
            "set_member",
            _padded(),
            server="synthetic-set",
            tool="a_tool",
        ),
        OffloadCase(
            "configured_exemption",
            "set_non_member_stores",
            _padded(),
            server="synthetic-set",
            tool="c_tool",
        ),
        OffloadCase(
            "configured_exemption",
            "case_mismatch_stores",
            _padded(),
            server="Synthetic-safe",
            tool="small_tool",
        ),
        OffloadCase("failed", "success_false_stays_inline", _padded(success=False)),
        OffloadCase("failed", "error_field_stays_inline", _padded(error="synthetic failure")),
        OffloadCase(
            "failed",
            "call_tool_result_is_error_stays_inline",
            CallToolResult(content=[TextContent(type="text", text="e" * OVER)], isError=True),
        ),
        OffloadCase(
            "failed",
            "explicit_success_beats_error_stores",
            _padded(success=True, error="ignored"),
        ),
        OffloadCase("failed", "null_error_stores", _padded(error=None)),
        OffloadCase(
            "non_text",
            "image_content_stays_inline",
            CallToolResult(
                content=[
                    TextContent(type="text", text="i" * OVER),
                    ImageContent(type="image", data="AAAA", mimeType="image/png"),
                ]
            ),
        ),
        OffloadCase("non_text", "text_only_control_stores", _text_result("i" * OVER)),
        OffloadCase(
            "handoff",
            "handoff_at_cap_stays_inline",
            "h" * HANDOFF_INLINE_CHARS,
            config="handoff",
            server=HANDOFF_SERVER,
            tool=HANDOFF_TOOL,
        ),
        OffloadCase(
            "handoff",
            "handoff_one_past_cap_stores",
            "h" * (HANDOFF_INLINE_CHARS + 1),
            config="handoff",
            server=HANDOFF_SERVER,
            tool=HANDOFF_TOOL,
        ),
        OffloadCase(
            "handoff",
            "other_tool_at_cap_stores",
            "h" * HANDOFF_INLINE_CHARS,
            config="handoff",
            server=HANDOFF_SERVER,
            tool=HANDOFF_TOOL + "_synthetic",
        ),
        OffloadCase("threshold", "text_at_threshold_stays_inline", "t" * 2_500),
        OffloadCase("threshold", "text_one_past_threshold_stores", "t" * 2_501),
        OffloadCase("threshold", "non_bmp_at_threshold_stays_inline", ROCKET * 2_500),
        OffloadCase("threshold", "non_bmp_one_past_threshold_stores", ROCKET * 2_501),
        OffloadCase("threshold", "json_at_threshold_stays_inline", {"k": "a" * 2_487}),
        OffloadCase("threshold", "json_one_past_threshold_stores", {"k": "a" * 2_488}),
        OffloadCase("threshold", "escaped_json_counts_escapes_stores", {"k": E_ACUTE * 420}),
        OffloadCase("too_large", "text_at_storage_cap_stores", "L" * 10_000),
        OffloadCase("too_large", "text_one_past_storage_cap", "L" * 10_001),
        OffloadCase("too_large", "json_past_storage_cap", {"rows": ["r" * 100] * 100}),
    ]


def _envelope_cases() -> list[OffloadCase]:
    many_keys: dict[str, object] = {}
    kinds: tuple[object, ...] = ({"x": 1}, [1, 2, 3], None, True, 7, 1.5, "s")
    for index in range(25):
        many_keys[f"k{index:02d}{E_ACUTE}"] = kinds[index % len(kinds)]
    scalars: dict[str, object] = {f"a{index:02d}": index for index in range(20)}
    # List values are not scalar fields, so only the structure has to give way.
    long_keys = {f"key-{index:02d}-" + "k" * 90: [index] for index in range(20)}
    # Scalar values under the same keys fill the budget first, so the envelope degrades.
    long_scalar_keys = {f"key-{index:02d}-" + "k" * 90: index for index in range(20)}
    return [
        OffloadCase(
            "stored",
            "json_outcome_fields",
            _padded(status="ok", success=True, task_id="t-1"),
        ),
        OffloadCase("stored", "text_call_tool_result", _text_result("first line", "y" * OVER)),
        OffloadCase(
            "stored",
            "structured_call_tool_result",
            CallToolResult(
                content=[TextContent(type="text", text="ignored")],
                structuredContent={"docs": ["d" * OVER], "id": 7},
            ),
        ),
        OffloadCase("stored", "top_level_list", [f"item-{index:03d}" for index in range(300)]),
        OffloadCase("stored", "bare_big_integer", int("9" * OVER)),
        OffloadCase(
            "stored",
            "long_identities_are_bounded",
            _padded(),
            server="s" * 200,
            tool="t" * 200,
        ),
        OffloadCase("summary", "more_than_twenty_keys", _padded(**many_keys)),
        OffloadCase(
            "summary",
            "scalar_cap_and_priority",
            _padded(
                **scalars,
                state={"is_closed": True, "is_claimed": False},
                id="id-1",
                error_code=None,
                long="l" * 257,
                edge="e" * 256,
            ),
        ),
        OffloadCase("summary", "nested_state_is_not_kept", _padded(state={"nested": {"x": 1}})),
        OffloadCase("summary", "structure_truncated", _padded(**long_keys)),
        OffloadCase(
            "preview",
            "preview_fits_non_bmp_and_controls",
            ("a" + ROCKET + "\x01") * 900,
            config="wide_preview",
        ),
        OffloadCase(
            "matches",
            "matches_fit_whole",
            _padded(),
            intent=OFFLOAD_INTENT,
            hits=(("chunk-1", 8.1), ("chunk-2", 4.25)),
            rows=_rows(2, "matched section"),
        ),
        OffloadCase(
            "matches",
            "matches_trimmed_and_truncated",
            _padded(),
            intent=OFFLOAD_INTENT,
            hits=tuple((f"chunk-{index}", 10.0 - index) for index in range(5)),
            rows=_rows(5, ("m" + E_ACUTE) * 300),
        ),
        OffloadCase(
            "matches",
            "matches_empty_at_zero_limit",
            _padded(),
            config="no_matches",
            intent=OFFLOAD_INTENT,
        ),
        OffloadCase(
            "matches",
            "matches_absent_when_search_fails",
            _padded(),
            intent=OFFLOAD_INTENT,
            search_fails=True,
        ),
        OffloadCase("store_failure", "save_raises", _padded(), store_fails=True),
        OffloadCase("store_failure", "no_project", _padded(), project_id=None),
        OffloadCase(
            "degraded",
            "control_identities_degrade",
            _padded(success=True),
            server="\x01" * 130,
            tool="\x02" * 130,
        ),
        OffloadCase(
            "degraded",
            "control_identities_degrade_after_store_failure",
            _padded(success=True),
            server="\x01" * 130,
            tool="\x02" * 130,
            store_fails=True,
        ),
        OffloadCase("degraded", "scalar_fields_crowd_out_the_rest", _padded(**long_scalar_keys)),
    ]


def offload_cases() -> list[OffloadCase]:
    return [*_decision_cases(), *_envelope_cases()]


def _input_json(result: object) -> str:
    if isinstance(result, CallToolResult):
        return json.dumps(result.model_dump(mode="json", by_alias=True), ensure_ascii=True)
    return json.dumps(result, ensure_ascii=True)


def _python_input(result: object) -> object:
    # A plain value goes through the same JSON text the native replay parses.
    if isinstance(result, CallToolResult):
        return result
    return json.loads(_input_json(result))


def _run_offloader(case: OffloadCase, python_input: object) -> object:
    config = ToolResultOffloadConfig(**OFFLOAD_CONFIGS[case.config])
    store = MagicMock(spec=ToolResultStore)
    if case.store_fails:
        store.save.side_effect = RuntimeError("synthetic storage failure")
    else:
        store.save.return_value = OFFLOAD_RESULT_ID
    db = MagicMock(spec=HubDatabase)
    db.fetchone.side_effect = list(case.rows)
    search = MagicMock()
    if case.search_fails:
        search.search.side_effect = RuntimeError("synthetic search failure")
    else:
        search.search.return_value = [SearchHit(id=hit, score=score) for hit, score in case.hits]
    with patch.object(result_offload, "BM25SearchBackend", return_value=search):
        offloader = result_offload.ToolResultOffloader(
            cast(ToolResultStore, store), cast(HubDatabase, db), config, lambda: None
        )
    return asyncio.run(
        offloader.maybe_offload(
            server_name=case.server,
            tool_name=case.tool,
            result=python_input,
            session_id=OFFLOAD_SESSION_ID,
            intent=case.intent,
            project_id=case.project_id,
        )
    )


def _builder_matches(case: OffloadCase, stored: bool) -> list[dict[str, object]] | None:
    """The match list `_build_envelope` received: None when no search result was attached."""
    if not stored or case.intent is None or case.search_fails:
        return None
    if OFFLOAD_CONFIGS[case.config]["intent_match_limit"] == 0:
        return []
    return [
        {
            "ordinal": row["ordinal"],
            "start_offset": row["start_offset"],
            "end_offset": row["end_offset"],
            "score": score,
            "content": row["content"],
        }
        for (_hit, score), row in zip(case.hits, case.rows, strict=True)
    ]


def _offload_record(case: OffloadCase) -> dict[str, object]:
    python_input = _python_input(case.result)
    record: dict[str, object] = {
        "group": case.group,
        "name": case.name,
        "config": case.config,
        "server": case.server,
        "tool": case.tool,
        "input_json": _input_json(case.result),
        "failed": classify_raw_tool_result(python_input).status is ToolOutcomeStatus.FAILED,
    }
    actual = _run_offloader(case, python_input)
    if actual is python_input:
        record["decision"] = "inline"
        return record
    assert isinstance(actual, dict)
    serialized = result_offload._serialize_success_result(python_input)
    total_chars = len(serialized.text)
    too_large = actual.get("offloaded") is False
    stored = not too_large and not case.store_fails and case.project_id is not None
    record["decision"] = "too_large" if too_large else "store"
    record["content_kind"] = serialized.content_kind
    record["total_chars"] = total_chars
    record["envelope"] = {
        "builder": "too_large" if too_large else "build",
        "stored_chars": total_chars if stored else 0,
        "result_id": OFFLOAD_RESULT_ID if stored else None,
        "matches": _builder_matches(case, stored),
        "json": json.dumps(actual, ensure_ascii=True),
    }
    return record


SERIALIZE_INPUTS: tuple[tuple[str, object], ...] = (
    (
        "structured_content_wins_over_text",
        CallToolResult(
            content=[TextContent(type="text", text="ignored")],
            structuredContent={"b": 1, "a": [1, 2], E_ACUTE: ROCKET},
        ),
    ),
    (
        "empty_structured_content_is_json",
        CallToolResult(content=[TextContent(type="text", text="ignored")], structuredContent={}),
    ),
    ("text_items_join_with_newlines", _text_result("first", "second", "")),
    ("single_text_item", _text_result("only " + E_ACUTE + ROCKET)),
    ("no_content_items", CallToolResult(content=[])),
    ("plain_string", "plain " + E_ACUTE + " " + ROCKET + "\n\x01"),
    (
        "mapping",
        {"success": True, "nested": {"x": [1, 2.5, None]}, "empty": {}, "list": [], "s": "\x7f"},
    ),
    ("list", [1, "two", {"three": 3}, [], {}]),
    ("integer", 42),
    ("big_integer", 12345678901234567890123),
    ("float", 1.5),
    ("boolean", True),
    ("null", None),
)


def _serialize_record(name: str, result: object) -> dict[str, object]:
    serialized = result_offload._serialize_success_result(_python_input(result))
    return {
        "name": name,
        "input_json": _input_json(result),
        "text": serialized.text,
        "content_kind": serialized.content_kind,
    }


def build_offload_vectors() -> dict[str, object]:
    """Compute every offload vector from Python's offloader."""
    return {
        "generator": GENERATOR,
        "configs": {
            name: ToolResultOffloadConfig(**values).model_dump()
            for name, values in OFFLOAD_CONFIGS.items()
        },
        "serialize": [_serialize_record(name, result) for name, result in SERIALIZE_INPUTS],
        "cases": [_offload_record(case) for case in offload_cases()],
    }


def _committed_offload() -> dict[str, Any]:
    loaded = json.loads(OFFLOAD_FIXTURE.read_text(encoding="utf-8"))
    assert isinstance(loaded, dict)
    return loaded


def _cases_in(fixture: Mapping[str, Any], group: str) -> list[dict[str, Any]]:
    return [case for case in fixture["cases"] if case["group"] == group]


def test_offload_fixture_equals_python_regeneration() -> None:
    assert _committed_offload() == build_offload_vectors()


def test_offload_fixture_text_is_the_canonical_rendering() -> None:
    assert OFFLOAD_FIXTURE.read_text(encoding="utf-8") == _render_fixture(build_offload_vectors())


@pytest.mark.parametrize(
    "group",
    [
        "disabled",
        "mandatory_exemption",
        "configured_exemption",
        "failed",
        "non_text",
        "handoff",
        "threshold",
        "too_large",
    ],
)
def test_each_decision_group_pairs_a_gated_case_with_a_stored_control(group: str) -> None:
    decisions = {case["decision"] for case in _cases_in(_committed_offload(), group)}
    gated = "too_large" if group == "too_large" else "inline"
    assert decisions == {gated, "store"}


def test_failed_flags_follow_the_python_classifier() -> None:
    fixture = _committed_offload()
    flagged = {case["name"] for case in fixture["cases"] if case["failed"]}
    assert flagged == {
        "success_false_stays_inline",
        "error_field_stays_inline",
        "call_tool_result_is_error_stays_inline",
    }


def test_offload_envelopes_cover_every_builder_path() -> None:
    envelopes = [
        (case["name"], case["envelope"], json.loads(case["envelope"]["json"]))
        for case in _committed_offload()["cases"]
        if "envelope" in case
    ]
    builders = {envelope["builder"] for _name, envelope, _value in envelopes}
    assert builders == {"build", "too_large"}
    degraded = {name for name, _envelope, value in envelopes if "guidance" not in value}
    assert degraded == {
        "control_identities_degrade",
        "control_identities_degrade_after_store_failure",
        "scalar_fields_crowd_out_the_rest",
    }
    by_name = {name: value for name, _envelope, value in envelopes}
    assert by_name["matches_empty_at_zero_limit"]["matches"] == []
    trimmed = by_name["matches_trimmed_and_truncated"]["matches"]
    assert 0 < len(trimmed) < 5
    assert len(trimmed[-1]["content"]) < 600
    assert "matches" not in by_name["matches_absent_when_search_fails"]
    assert by_name["save_raises"]["retrieval_available"] is False
    assert ELLIPSIS in by_name["more_than_twenty_keys"]["structure"]["keys"]
    assert 0 < len(by_name["structure_truncated"]["structure"]["keys"]) < 20


def main() -> None:
    """Rewrite the committed fixtures from the Python functions."""
    FIXTURE_DIR.mkdir(parents=True, exist_ok=True)
    ERROR_TEXT_FIXTURE.write_text(_render_fixture(build_error_text_vectors()), encoding="utf-8")
    OFFLOAD_FIXTURE.write_text(_render_fixture(build_offload_vectors()), encoding="utf-8")


if __name__ == "__main__":
    main()
