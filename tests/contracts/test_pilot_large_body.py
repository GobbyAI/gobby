"""The send-time large body generator and the tasks_http cases that send a large text.

A template and its recorded copy hold a placeholder; the sender expands it into the generated
text just before the request leaves, and the collected answer is contracted back, so no corpus
file holds the large text. The generated text repeats one ASCII unit cut to the size; the Rust
self-replay generates it from the same unit.
"""

from __future__ import annotations

import json
from collections.abc import Iterator, Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import pilot_family, pilot_large_body, pilot_replay, pilot_scan, recorder_v3
from tests.contracts.recorder_v3_redact import SecretRegistry

pytestmark = pytest.mark.unit

FAMILY = "tasks_http"
UNIT_TEXT = "synthetic large body text. "
MIB = 1_048_576
SMALL = 40
PRE_COMMIT_LIMIT_BYTES = 500 * 1024
LONGEST_KEPT_TEXT = 64 * 1024
LARGE_BODY_CASES = (
    ("tasks_http_create_large_body", "description"),
    ("tasks_http_update_large_body", "description"),
    ("tasks_http_comment_create_large_body", "body"),
)


def _generated(size: int) -> str:
    """The generated text of ``size`` bytes, built here from the unit alone."""
    return (UNIT_TEXT * (size // len(UNIT_TEXT) + 1))[:size]


def _http_case(body: Any, response_body: Any = None) -> dict[str, Any]:
    return {
        "name": "synthetic_large_body",
        "kind": "http",
        "credential": "none",
        "request": {
            "method": "POST",
            "path": "/api/tasks",
            "query": {},
            "headers": {},
            "body": body,
        },
        "response": {
            "status": 201,
            "headers": {"content-type": "application/json"},
            "body": response_body,
        },
        "mask": [],
    }


@dataclass
class _EchoDaemon:
    """A group daemon stand-in whose answer echoes the generated text in a created row."""

    run_home: Path
    registry: SecretRegistry

    def send(self, case: Mapping[str, Any]) -> Any:
        return {
            "status": 201,
            "headers": {"content-type": "application/json"},
            "body": {"title": "Synthetic large task", "description": _generated(MIB)},
        }


def _strings(node: Any) -> Iterator[str]:
    if isinstance(node, str):
        yield node
    elif isinstance(node, Mapping):
        for value in node.values():
            yield from _strings(value)
    elif isinstance(node, list):
        for value in node:
            yield from _strings(value)


@pytest.mark.parametrize("size", [MIB, SMALL])
def test_placeholder_expands_to_the_generated_text(size: int) -> None:
    template = {"title": "Synthetic large task", "description": pilot_large_body.placeholder(size)}

    expanded = pilot_large_body.expand(template)
    text = str(expanded.get("description", ""))
    same = expanded == {"title": "Synthetic large task", "description": _generated(size)}

    assert same, f"a {size}-byte placeholder expands to {len(text)} characters: {text[:60]!r}"
    assert template["description"] == pilot_large_body.placeholder(size), "the template changed"


def test_an_embedded_placeholder_expands_inside_its_text() -> None:
    held = f"before {pilot_large_body.placeholder(SMALL)} after"

    expanded = pilot_large_body.expand([held])

    assert expanded == [f"before {_generated(SMALL)} after"], f"the text expands to {expanded}"


def test_generated_text_holds_no_refused_shape() -> None:
    text = str(pilot_large_body.expand(pilot_large_body.placeholder()))

    assert len(text) == MIB, f"the default placeholder expands to {len(text)} characters"
    assert text.isascii(), "the generated text is not ASCII"
    assert pilot_scan.find_shapes(text) == [], "the generated text holds a refused shape"


def test_sizes_are_read_from_every_placeholder_of_a_case() -> None:
    case = _http_case({"title": "Synthetic", "description": pilot_large_body.placeholder()})
    case["request"]["headers"] = {"X-Synthetic": pilot_large_body.placeholder(SMALL)}

    found = pilot_large_body.sizes(case)
    none = pilot_large_body.sizes(_http_case({"title": "Synthetic"}))

    assert found == frozenset({MIB, SMALL}), f"the case's placeholder sizes are {sorted(found)}"
    assert none == frozenset(), f"a case without a placeholder has sizes {sorted(none)}"


def test_contract_returns_each_exact_echo_to_its_placeholder() -> None:
    text = _generated(MIB)
    marker = pilot_large_body.placeholder()
    altered = text[:-1] + "!"
    truncated = text[:1000]
    collected = {
        "response": {"body": {"description": text, "summary": truncated}},
        "db_delta": [{"changed": [{"column": "description", "before": None, "after": text}]}],
        "side_effects": [[json.dumps({"task": {"description": text}}), altered]],
    }
    expected = {
        "response": {"body": {"description": marker, "summary": truncated}},
        "db_delta": [{"changed": [{"column": "description", "before": None, "after": marker}]}],
        "side_effects": [[json.dumps({"task": {"description": marker}}), altered]],
    }

    contracted = pilot_large_body.contract(collected, {MIB})
    longest = max(len(item) for item in _strings(contracted))

    assert contracted == expected, f"after contraction the longest text is {longest} characters"


def test_recorder_sends_the_expanded_text_and_keeps_the_placeholder(tmp_path: Path) -> None:
    marker = pilot_large_body.placeholder()
    case = _http_case({"title": "Synthetic large task", "description": marker})
    sent: list[Any] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(json.loads(request.content))
        return httpx.Response(201, json={"id": "synthetic"})

    client = httpx.Client(base_url="http://127.0.0.1:9", transport=httpx.MockTransport(answer))
    with client:
        recorder_v3._send("http", case, client, None, operator={}, scratch=tmp_path)
    description = str(sent[0].get("description", "")) if sent else ""

    assert description == _generated(MIB), f"the sent description is {len(description)} bytes"
    assert case["request"]["body"]["description"] == marker, "the case lost its placeholder"


def test_pipeline_contracts_the_echoed_text_to_the_placeholder(tmp_path: Path) -> None:
    marker = pilot_large_body.placeholder()
    case = _http_case(
        {"title": "Synthetic large task", "description": marker},
        {"title": "Synthetic large task", "description": marker},
    )
    daemon = _EchoDaemon(run_home=tmp_path, registry=SecretRegistry())

    collected = pilot_replay.collect_redact_normalize(
        case, daemon=daemon, after_pass_observation=None
    )
    description = str(collected.response.get("body", {}).get("description", ""))

    assert description == marker, f"the collected description is {len(description)} characters"
    pilot_replay.replay_case(case, daemon=daemon)


def _recorded(name: str) -> dict[str, Any]:
    found = [case for case in pilot_family.family_cases(FAMILY) if case.get("name") == name]
    return found[0] if found else {}


@pytest.mark.parametrize(("name", "field"), LARGE_BODY_CASES)
def test_large_body_case_sends_the_placeholder(name: str, field: str) -> None:
    recorded = _recorded(name)
    template_path = pilot_family.V3_DIR / "templates" / f"{name}.json"
    template = json.loads(template_path.read_text()) if template_path.is_file() else {}
    held = (recorded.get("request") or {}).get("body") or {}
    templated = (template.get("request") or {}).get("body") or {}

    assert recorded, f"{name} is not recorded in the {FAMILY} family"
    assert held.get(field) == pilot_large_body.placeholder(), f"{name} sends {field} as is"
    assert templated.get(field) == pilot_large_body.placeholder(), f"{name}'s template differs"


@pytest.mark.parametrize("name", [name for name, _field in LARGE_BODY_CASES])
def test_large_body_case_files_hold_no_large_text(name: str) -> None:
    paths = [
        pilot_family.V3_DIR / f"{name}.json",
        pilot_family.V3_DIR / "templates" / f"{name}.json",
    ]
    present = [path for path in paths if path.is_file()]
    sizes = {path.name: path.stat().st_size for path in present}
    longest = max(
        (len(text) for path in present for text in _strings(json.loads(path.read_text()))),
        default=0,
    )

    assert len(present) == 2, f"{name} has {len(present)} of its recorded and template files"
    assert max(sizes.values()) < PRE_COMMIT_LIMIT_BYTES, f"{name} file sizes {sizes}"
    assert longest < LONGEST_KEPT_TEXT, f"{name} keeps a text of {longest} characters"
