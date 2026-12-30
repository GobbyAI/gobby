"""Version 3 and 4 command parity and shared refusals for the hub-node corpus."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest
from pydantic import ValidationError

from gobby.hub.node_commands import (
    CONTRACT_VERSION,
    MergeCommand,
    MergeResult,
    NodeModel,
    OkReply,
    RemoveCommand,
    RemoveResult,
    StatusCommand,
    StatusResult,
    parse_message,
    round_trip_message,
)

_ROOT = Path(__file__).resolve().parents[2]
_CORPUS = _ROOT / "crates" / "gdaemon" / "tests" / "fixtures" / "node_commands" / "corpus.json"
# The version 3 commands and one reply per outcome, with each one's v3 model.
_V3_MESSAGES: tuple[tuple[str, type[NodeModel]], ...] = (
    ("command.workspace.merge", MergeCommand),
    ("command.workspace.remove", RemoveCommand),
    ("command.checkout.status", StatusCommand),
    ("reply.workspace.merge.merged", MergeResult),
    ("reply.workspace.merge.already_merged", MergeResult),
    ("reply.workspace.merge.conflict", MergeResult),
    ("reply.workspace.merge.target_dirty", MergeResult),
    ("reply.workspace.merge.busy", MergeResult),
    ("reply.workspace.remove.removed", RemoveResult),
    ("reply.workspace.remove.dirty", RemoveResult),
    ("reply.workspace.remove.unmerged", RemoveResult),
    ("reply.workspace.remove.busy", RemoveResult),
    ("reply.checkout.status", StatusResult),
    ("reply.checkout.status.nulls", StatusResult),
)
# The version 4 checkout.read command with both query forms, both replies and the three error replies.
_V4_MESSAGES: tuple[str, ...] = (
    "command.checkout.read.files",
    "command.checkout.read.git",
    "reply.checkout.read.files",
    "reply.checkout.read.git",
    "reply.checkout.read.error.invalid_payload",
    "reply.checkout.read.error.no_project_root",
    "reply.checkout.read.error.outside",
)


def _corpus_list(key: str) -> list[dict[str, Any]]:
    loaded = json.loads(_CORPUS.read_text(encoding="utf-8"))
    entries = loaded[key]
    assert isinstance(entries, list)
    return entries


def test_v3_commands_round_trip() -> None:
    messages = {message["name"]: message for message in _corpus_list("messages")}
    for name, model in _V3_MESSAGES:
        message = messages[name]
        parsed = parse_message(message["kind"], message["json"])
        if isinstance(parsed, OkReply):
            assert parsed.v == CONTRACT_VERSION, name
            assert isinstance(parsed.result, model), name
        else:
            assert isinstance(parsed, model), name
            assert isinstance(parsed, MergeCommand | RemoveCommand | StatusCommand), name
            assert parsed.v == CONTRACT_VERSION, name
        encoded = round_trip_message(message["kind"], message["json"])
        assert encoded == message["json"], name


def test_v4_checkout_read_round_trips() -> None:
    messages = {message["name"]: message for message in _corpus_list("messages")}
    for name in _V4_MESSAGES:
        assert name in messages, name
        message = messages[name]
        assert json.loads(message["json"])["v"] == CONTRACT_VERSION, name
        encoded = round_trip_message(message["kind"], message["json"])
        assert encoded == message["json"], name


def test_all_seven_transcript_contracts_round_trip() -> None:
    corpus = json.loads(_CORPUS.with_name("transcript.json").read_text(encoding="utf-8"))
    commands = []
    request_id = "c1111111-1111-4111-8111-111111111111"
    for case in corpus["cases"]:
        name = case["command"]
        commands.append(name)
        payload = {**corpus["transcript"], **case["query"]}
        command = {
            "type": "command",
            "v": CONTRACT_VERSION,
            "request_id": request_id,
            "command": name,
            "payload": payload,
        }
        reply = {
            "type": "reply",
            "v": CONTRACT_VERSION,
            "request_id": request_id,
            "ok": True,
            "result": case["result"],
        }
        for kind, frame in (("command", command), ("reply", reply)):
            assert json.loads(round_trip_message(kind, json.dumps(frame))) == frame, name

        payload["machine_id"] = "11111111-1111-4111-8111-111111111111"
        with pytest.raises(ValidationError, match="machine_id"):
            round_trip_message("command", json.dumps(command))
        del payload["machine_id"]
        del payload["transcript_path"]
        with pytest.raises(ValidationError, match="transcript_path"):
            round_trip_message("command", json.dumps(command))

    assert commands == [
        "transcript.read",
        "transcript.window",
        "transcript.search",
        "transcript.status",
        "transcript.restore",
        "transcript.compact_boundary",
        "transcript.process",
    ]


def _named(entries: list[dict[str, Any]], name: str) -> dict[str, Any]:
    return next(entry for entry in entries if entry["name"] == name)


def _invalid_error(message: dict[str, Any]) -> str:
    """Return the validation error for an invalid entry, or '' when it parses."""
    try:
        parse_message(message["kind"], message["json"])
    except ValidationError as caught:
        return str(caught)
    return ""


def test_invalid_messages_fail() -> None:
    invalid = _corpus_list("invalid")
    assert len(invalid) == 35
    for message in invalid:
        assert message["expect"]["python"] in _invalid_error(message), message["name"]


def test_invalid_expectation_detects_changed_cause() -> None:
    invalid = _corpus_list("invalid")
    omitted = _named(invalid, "invalid.omitted_nullable")
    unknown = _named(invalid, "invalid.unknown_field")
    fragment = omitted["expect"]["python"]
    assert fragment in _invalid_error(omitted)
    changed = {**omitted, "kind": unknown["kind"], "json": unknown["json"]}
    assert fragment not in _invalid_error(changed)
