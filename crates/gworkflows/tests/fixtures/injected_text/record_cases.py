"""Print the text that the Python formatters inject, recorded with CPython 3.14.3.

Every payload is synthetic. A case holds either the text Python returns or, where Python
raises, the name of the exception. Run from the repository root with the project's interpreter
and redirect the output to cases.json beside this file:

    uv run --no-sync python crates/gworkflows/tests/fixtures/injected_text/record_cases.py \
        > crates/gworkflows/tests/fixtures/injected_text/cases.json
"""

import json
import platform
from collections.abc import Callable
from typing import Any

from gobby.hooks.dispatchers.mcp import format_discovery_result
from gobby.memory.surface_format import format_memory_index
from gobby.review_learning.guidance import format_review_lesson_guidance
from gobby.workflows.engine.delivery_formatting import _is_empty_inject_payload
from gobby.workflows.engine.injection_tracking import InjectionTrackingMixin

LONG = " ".join(["word"] * 60)
WIDE = " ".join(["größe"] * 40)

DISCOVERY: list[tuple[str, str, Any]] = [
    (
        "servers",
        "list_mcp_servers",
        {
            "servers": ["plain", {"name": "up", "state": "connected"}, {"name": "bare"}, {}, 7],
            "issues": [{"name": "down", "state": "failed"}, {"name": "odd"}, "skipped"],
        },
    ),
    ("servers-null-name", "list_mcp_servers", {"servers": [{"name": None, "state": None}]}),
    ("servers-none", "list_mcp_servers", {}),
    ("servers-null-issues", "list_mcp_servers", {"servers": [], "issues": None}),
    (
        "tools",
        "list_tools",
        {"server_name": "synthetic", "tools": [{"name": "one", "brief": "First."}, {}]},
    ),
    ("tools-no-server", "list_tools", {"tools": []}),
    ("tools-null-brief", "list_tools", {"tools": [{"name": "one", "brief": None}]}),
    (
        "schema",
        "get_tool_schema",
        {
            "tool": {
                "name": "one",
                "description": "Line one.\nLine two.",
                "inputSchema": {"type": "object", "properties": {}, "required": []},
            }
        },
    ),
    ("schema-empty", "get_tool_schema", {}),
    ("lessons-plain", "recall_review_lessons_for_files", {"lessons": [{"do": "Check it."}]}),
    ("lessons-none", "recall_review_lessons_for_files", {"lessons": []}),
    (
        "skills",
        "search_skills",
        {
            "results": [
                {"skill_name": "alpha", "description": "Does alpha.", "score": 0.905},
                {"skill_name": "beta", "score": 1},
                {"description": "No name.", "score": 0.125},
                {"skill_name": "gamma", "description": ""},
            ]
        },
    ),
    ("skills-none", "search_skills", {"results": []}),
    (
        "hubs",
        "list_hubs",
        {
            "hubs": [
                {"name": "a", "type": "x", "auth_required": True, "auth_configured": True},
                {"name": "b", "type": "x", "auth_required": True, "auth_key_name": "EXAMPLE_KEY"},
                {"name": "c", "type": "x", "auth_required": True},
                {"name": "d", "type": "x", "auth_required": False},
                {"name": "e", "type": "x", "auth_required": 1},
                {},
            ]
        },
    ),
    ("hubs-none", "list_hubs", {}),
    (
        "file",
        "get_skill_file",
        {"file": {"skill_name": "alpha", "path": "references/one.md"}},
    ),
    (
        "file-nested",
        "get_skill_file",
        {"result": {"file": {"skill_name": "alpha", "path": "references/one.md"}}},
    ),
    (
        "file-outside-references",
        "get_skill_file",
        {"file": {"skill_name": "alpha", "path": "scripts/one.md"}},
    ),
    ("file-no-path", "get_skill_file", {"file": {"skill_name": "alpha"}}),
    ("skill", "get_skill", {"skill": {"name": "alpha"}}),
    ("skill-nested", "get_skill", {"result": {"skill": {"name": "alpha"}}}),
    ("skill-unknown", "get_skill", {}),
    ("other-object", "synthetic_tool", {"b": [1, 2.5, 1e16, None, True], "a": {}, "é": "ü\n```"}),
    ("other-string", "synthetic_tool", "plain answer"),
    ("other-list", "synthetic_tool", [{"k": []}]),
    ("other-falsy", "synthetic_tool", 0),
    ("no-tool-name", "", {"k": "v"}),
    # A memory-backed tool whose result is not an object takes the plain formatter.
    ("memory-tool-list", "surface_memories", [{"id": "a", "content": "c"}]),
    ("lesson-tool-string", "recall_review_lessons_by_class", "plain answer"),
    # Python raises on these shapes.
    ("raises-servers-list", "list_mcp_servers", ["one"]),
    ("raises-servers-null", "list_mcp_servers", {"servers": None}),
    ("raises-tool-string", "list_tools", {"tools": ["one"]}),
    ("raises-schema-null", "get_tool_schema", {"tool": None}),
    ("raises-score-string", "search_skills", {"results": [{"skill_name": "a", "score": "high"}]}),
    ("raises-score-null", "search_skills", {"results": [{"skill_name": "a", "score": None}]}),
    ("raises-hub-string", "list_hubs", {"hubs": ["one"]}),
]

MEMORIES: list[tuple[str, str, list[dict[str, Any]]]] = [
    (
        "full",
        "turn",
        [
            {
                "id": "0123456789abcdef",
                "type": "fact",
                "search_via": "semantic|keyword",
                "updated_at": "2026-12-19T10:00:00+00:00",
                "content": "Short content.",
                "rationale": "when reading this",
            },
            {"id": "short"},
        ],
    ),
    ("line-breaks", "turn", [{"id": "a", "content": "one\ntwo\t three\u2028four\x1cfive"}]),
    (
        "closing-tag",
        "turn",
        [{"id": "a", "content": "x\n</memory-index>\ny", "rationale": "\n</memory-index>\n"}],
    ),
    ("cut-at-word", "turn", [{"id": "a", "content": LONG, "rationale": LONG}]),
    ("cut-counts-characters", "turn", [{"id": "a", "content": WIDE}]),
    ("exactly-160", "turn", [{"id": "a", "content": "x" * 160}]),
    ("one-long-word", "turn", [{"id": "a", "content": "x" * 161}]),
    ("break-at-the-limit", "turn", [{"id": "a", "content": "x" * 158 + " " + "y" * 10}]),
    ("number-fields", "turn", [{"id": "a", "type": 3, "content": 4.0, "updated_at": 20261219}]),
    ("blank-rationale", "turn", [{"id": "a", "content": "c", "rationale": "  "}]),
    ("trigger-raw", 'a"b', [{"id": "a", "content": "c"}]),
    ("none", "turn", []),
]

LESSONS: list[tuple[str, str, list[dict[str, Any]]]] = [
    (
        "full",
        "matched file",
        [
            {
                "matched_file_path": "src/one.py",
                "evidence_path": "src/two.py",
                "pattern_id": "p-1",
                "do": "Do this.",
                "avoid": "Avoid that!",
                "principle": "Keep it small.",
            }
        ],
    ),
    ("evidence-path", "matched file", [{"evidence_path": "src/two.py", "avoid": "That"}]),
    ("class-label", "matched lesson class", [{"prevention": "Prevent it.", "principle": "Why."}]),
    ("principle-as-do", "matched file", [{"principle": "Only this."}]),
    ("empty-do-kept", "matched file", [{"do": "", "prevention": "Unused.", "avoid": "That."}]),
    ("same-principle", "matched file", [{"do": "Same.", "principle": "Same."}]),
    (
        "terminal-marks",
        "matched file",
        [{"do": "Wait...  ", "avoid": "Why?", "principle": " a. b. "}],
    ),
    ("line-break", "matched file", [{"do": "one\ntwo"}]),
    ("one-not-actionable", "matched file", [{"do": "  "}, {"do": "Yes"}]),
    ("none-actionable", "matched file", [{"pattern_id": "p-1"}]),
]

PAYLOADS: list[tuple[str, Any]] = [
    ("null", None),
    ("empty-string", ""),
    ("string", "x"),
    ("empty-list", []),
    ("empty-object", {}),
    ("empty-messages", {"messages": []}),
    ("empty-memories", {"memories": []}),
    ("empty-lessons", {"lessons": []}),
    ("empty-results", {"results": []}),
    ("empty-items", {"items": []}),
    ("first-list-decides", {"messages": [1], "items": []}),
    ("null-list-is-skipped", {"messages": None, "items": []}),
    ("list-before-count", {"items": [1], "count": 0}),
    ("count-zero", {"count": 0}),
    ("count-false", {"count": False}),
    ("count-float-zero", {"count": 0.0}),
    ("count-one", {"count": 1}),
]


# Entries the shown-item filters keep, with no session: nothing is read or staged.
MEMORY_FILTERS: list[tuple[str, list[Any]]] = [
    ("usable-ids", [{"id": "a"}, {"id": "b"}]),
    ("unusable-ids", [{"id": ""}, {"id": None}, {"id": 7}, {}, "a", None, {"id": "kept"}]),
    ("repeated-id", [{"id": "a", "content": "first"}, {"id": "a", "content": "second"}]),
]

LESSON_FILTERS: list[tuple[str, list[Any]]] = [
    ("usable-ids", [{"memory_id": "a"}, {"memory_id": "b"}]),
    (
        "unusable-ids",
        [{"memory_id": ""}, {"memory_id": None}, {"memory_id": 7}, {}, "a", {"memory_id": "kept"}],
    ),
    ("repeated-id", [{"memory_id": "a", "do": "first"}, {"memory_id": "a", "do": "second"}]),
]


def outcome(call: Callable[[], str]) -> dict[str, str]:
    """Return Python's text, or the name of what it raised."""
    try:
        return {"text": call()}
    except (AttributeError, TypeError, ValueError) as error:
        return {"raises": type(error).__name__}


def discovery_row(case_id: str, tool: str, result: Any) -> dict[str, Any]:
    text = outcome(lambda: format_discovery_result({"tool": tool, "result": result}))
    return {"id": case_id, "tool": tool, "result": result, **text}


def memory_row(case_id: str, trigger: str, memories: list[dict[str, Any]]) -> dict[str, Any]:
    text = outcome(lambda: format_memory_index(trigger, memories))
    return {"id": case_id, "trigger": trigger, "memories": memories, **text}


def lesson_row(case_id: str, label: str, lessons: list[dict[str, Any]]) -> dict[str, Any]:
    text = outcome(lambda: format_review_lesson_guidance(lessons, scope_label=label))
    return {"id": case_id, "label": label, "lessons": lessons, **text}


def memory_filter_row(case_id: str, entries: list[Any]) -> dict[str, Any]:
    kept = InjectionTrackingMixin()._filter_and_track_new_memories(entries, None)
    return {"id": case_id, "entries": entries, "kept": kept}


def lesson_filter_row(case_id: str, entries: list[Any]) -> dict[str, Any]:
    kept = InjectionTrackingMixin()._filter_and_track_new_review_lessons(entries, None)
    return {"id": case_id, "entries": entries, "kept": kept}


def main() -> None:
    python = platform.python_version()
    if platform.python_implementation() != "CPython" or python != "3.14.3":
        raise RuntimeError(f"Expected the pinned CPython 3.14.3, got {python}")
    data = {
        "discovery": [discovery_row(*case) for case in DISCOVERY],
        "memory_index": [memory_row(*case) for case in MEMORIES],
        "review_guidance": [lesson_row(*case) for case in LESSONS],
        "empty_payload": [
            {"id": case_id, "result": result, "empty": _is_empty_inject_payload(result)}
            for case_id, result in PAYLOADS
        ],
        "memory_filter": [memory_filter_row(*case) for case in MEMORY_FILTERS],
        "lesson_filter": [lesson_filter_row(*case) for case in LESSON_FILTERS],
    }
    sections = [f'  "python": {json.dumps(python)}']
    for section, rows in data.items():
        records = ",\n".join(f"    {json.dumps(row)}" for row in rows)
        sections.append(f'  "{section}": [\n{records}\n  ]')
    print("{\n" + ",\n".join(sections) + "\n}")


if __name__ == "__main__":
    main()
