"""The comms_ext corpus: the communications behaviours the communications family left unrecorded.

The communications family records every comms route and tool, but twelve tools only as a refusal
and the inbound webhook only as a signature refusal. This family records, through the same
surfaces, the success of each of those tools, the webhook's challenge, ping and accepted
branches, the attachment refusals, the operator-message recovery and decision-answer joins, and
the WebSocket ``communications_event`` push for each event kind Python emits. State reaches each
of them (seeded channels and callers, signed bodies at a frozen clock, the loopback provider edge,
Python-written mailbox rows), so each needs a recorded case and no cannot-record row stands in
for one. Every test first requires the family's cases, so none passes on an absent corpus. The
operator CLI rows are recorded by the CLI family, so this family holds no CLI case.
"""

from __future__ import annotations

import json
import re
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from typing import Any

from tests.contracts import pilot_family, pilot_policy, pilot_scan
from tests.contracts.comms.credential_scan import find_credential_shapes

FAMILY = "comms_ext"
BASE_FAMILY = "communications"
PIN = ("comms_ext", "COMMS_EXT")
SERVER = "gobby-communications"
COMMS_KEY = re.compile(rf"^(HTTP (GET|POST|PUT|DELETE) /api/comms/\S+|MCP {SERVER}:\w+)$")
WEBHOOK_KEY = "HTTP POST /api/comms/webhooks/{channel_name}"
ATTACHMENT_KEY = "HTTP POST /api/comms/attachment"
WS_EVENT_TYPE = "communications_event"
# The twelve tools the communications family records only as a refusal or an error.
REFUSAL_ONLY_TOOLS = (
    "add_channel",
    "attach_conversation",
    "compose_status_report",
    "detach_conversation",
    "link_identity",
    "remove_channel",
    "resolve_operator_conversation",
    "send_attachment",
    "send_operator_attachment",
    "send_operator_message",
    "send_proactive_message",
    "set_channel_project",
)
# Each communications event Python broadcasts; an accepted webhook emits the received event.
WS_EVENTS = (
    "comms.message_sent",
    "comms.attachment_sent",
    "comms.message_received",
)
# The mailbox joins, recorded through a comms surface by a case of this name, each touching the
# comms message and the inter-session mailbox row it joins.
JOIN_CASES: dict[str, str] = {
    "operator message recovery": "comms_ext_operator_message_recovery",
    "decision answer claim": "comms_ext_decision_answer_claim",
    "decision answer block": "comms_ext_decision_answer_block",
}
JOIN_TABLES = frozenset({"comms_messages", "inter_session_messages"})


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, f"the {FAMILY} corpus has no recorded case"
    return cases


def _response(case: Mapping[str, Any]) -> Mapping[str, Any]:
    response = case.get("response")
    return response if isinstance(response, Mapping) else {}


def _content_type(case: Mapping[str, Any]) -> str:
    headers = _response(case).get("headers")
    value = headers.get("content-type") if isinstance(headers, Mapping) else None
    return str(value or "")


def _detail(case: Mapping[str, Any]) -> str:
    body = _response(case).get("body")
    return str(body.get("detail", "")) if isinstance(body, Mapping) else ""


def _keyed(cases: list[dict[str, Any]], key: str, status: int) -> list[dict[str, Any]]:
    return [
        case
        for case in cases
        if case.get("ledger_key") == key and pilot_family.http_status(case) == status
    ]


def _is_challenge(case: Mapping[str, Any]) -> bool:
    body = pilot_family.request_body(case)
    return (
        isinstance(body, Mapping)
        and body.get("type") == "url_verification"
        and _content_type(case).startswith("text/plain")
        and _response(case).get("body") == body.get("challenge")
    )


def _is_ping(case: Mapping[str, Any]) -> bool:
    return _content_type(case).startswith("application/json") and _response(case).get("body") == {
        "type": 1
    }


def _is_accepted(case: Mapping[str, Any]) -> bool:
    body = _response(case).get("body")
    return (
        isinstance(body, Mapping)
        and set(body) == {"status", "messages"}
        and body.get("status") == "ok"
        and isinstance(body.get("messages"), int)
    )


@dataclass(frozen=True)
class Behaviour:
    """A behaviour the family must record: its name and the cases that show it."""

    item: str
    shows: Callable[[list[dict[str, Any]]], list[dict[str, Any]]]


WEBHOOK_BEHAVIOURS = (
    Behaviour(
        f"{WEBHOOK_KEY} url_verification challenge",
        lambda cases: [c for c in _keyed(cases, WEBHOOK_KEY, 200) if _is_challenge(c)],
    ),
    Behaviour(
        f"{WEBHOOK_KEY} interaction_ping",
        lambda cases: [c for c in _keyed(cases, WEBHOOK_KEY, 200) if _is_ping(c)],
    ),
    Behaviour(
        f"{WEBHOOK_KEY} accepted",
        lambda cases: [c for c in _keyed(cases, WEBHOOK_KEY, 200) if _is_accepted(c)],
    ),
)
ATTACHMENT_BEHAVIOURS = (
    Behaviour(
        f"{ATTACHMENT_KEY} 400 bad filename",
        lambda cases: [
            c
            for c in _keyed(cases, ATTACHMENT_KEY, 400)
            if _detail(c) == "filename must be a bare .txt or .log name"
        ],
    ),
    Behaviour(
        f"{ATTACHMENT_KEY} 413 oversize",
        lambda cases: [
            c
            for c in _keyed(cases, ATTACHMENT_KEY, 413)
            if _detail(c).startswith("content exceeds ")
        ],
    ),
    Behaviour(
        f"{ATTACHMENT_KEY} 502 delivery failed",
        lambda cases: _keyed(cases, ATTACHMENT_KEY, 502),
    ),
)


def _uncovered(behaviours: tuple[Behaviour, ...], cases: list[dict[str, Any]]) -> list[str]:
    return [f"{behaviour.item}: no case" for behaviour in behaviours if not behaviour.shows(cases)]


def _captured_types(effect: Any) -> list[str]:
    """The frame types a WebSocket publish capture subscribes to, or none for another channel."""
    if not isinstance(effect, Mapping) or effect.get("channel") != "ws_publish":
        return []
    match = effect.get("match")
    types = match.get("types") if isinstance(match, Mapping) else None
    return [str(item) for item in types] if isinstance(types, list) else []


def _ws_frames(case: Mapping[str, Any]) -> list[Mapping[str, Any]]:
    """The recorded ``communications_event`` frames of a case's WebSocket publish captures."""
    frames: list[Mapping[str, Any]] = []
    for effect in case.get("side_effects", []) or []:
        if WS_EVENT_TYPE not in _captured_types(effect):
            continue
        frames.extend(
            frame
            for frame in effect.get("recorded", []) or []
            if isinstance(frame, Mapping) and frame.get("type") == WS_EVENT_TYPE
        )
    return frames


def test_comms_ext_family_declared_with_communications_on() -> None:
    cases = _cases()
    declared = pilot_family.manifest().get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest does not declare the {FAMILY} family as a python proxy family"
    )
    config = pilot_family.startup(FAMILY).get("config") or {}
    assert config.get("communications.enabled") is True, f"the {FAMILY} startup leaves comms off"
    wrong = [c["name"] for c in cases if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"{FAMILY} cases outside the family prefix: {wrong}"


def test_comms_ext_records_only_communications_surfaces() -> None:
    outside = [
        str(case["name"])
        for case in _cases()
        if not COMMS_KEY.match(str(case.get("ledger_key", "")))
    ]
    assert not outside, (
        f"{FAMILY} cases on surfaces other than the comms routes and tools: {outside}"
    )


def test_each_refusal_only_tool_records_its_success() -> None:
    cases = _cases()
    base = [c for c in pilot_family.family_cases(BASE_FAMILY) if c.get("kind") == "mcp"]
    refused = sorted(
        str(case["ledger_key"]).split(":", 1)[1]
        for case in base
        if not any(
            pilot_family.succeeded(other)
            for other in base
            if other.get("ledger_key") == case.get("ledger_key")
        )
    )
    assert refused == sorted(REFUSAL_ONLY_TOOLS), (
        f"the {BASE_FAMILY} family's refusal-only tools are {refused}"
    )
    missing = [
        tool
        for tool in REFUSAL_ONLY_TOOLS
        if not any(
            c.get("ledger_key") == f"MCP {SERVER}:{tool}" and pilot_family.succeeded(c)
            for c in cases
        )
    ]
    assert not missing, f"refusal-only tools without a success case: {missing}"


def test_webhook_challenge_ping_and_accepted_branches_are_recorded() -> None:
    problems = _uncovered(WEBHOOK_BEHAVIOURS, _cases())
    assert not problems, f"webhook branches missing: {problems}"


def test_attachment_refusals_are_recorded() -> None:
    problems = _uncovered(ATTACHMENT_BEHAVIOURS, _cases())
    assert not problems, f"attachment refusals missing: {problems}"


def test_each_communications_event_kind_records_its_push() -> None:
    cases = _cases()
    events = {str(frame.get("event")) for case in cases for frame in _ws_frames(case)}
    missing = [event for event in WS_EVENTS if event not in events]
    assert not missing, f"{WS_EVENT_TYPE} pushes missing: {missing}"
    renamed = [
        str(case["name"])
        for case in cases
        for effect in case.get("side_effects", []) or []
        if "comms_event" in _captured_types(effect)
    ]
    assert not renamed, f"cases capture a comms_event push Python never sends: {renamed}"


def test_mailbox_joins_are_recorded_through_their_surfaces() -> None:
    by_name = {str(case["name"]): case for case in _cases()}
    problems: list[str] = []
    for behaviour, name in JOIN_CASES.items():
        case = by_name.get(name)
        if case is None:
            problems.append(f"{behaviour}: no case {name}")
            continue
        tables = {
            table
            for part in ("added", "removed", "changed")
            for table, _row in pilot_family.recorded_rows(case, part)
        }
        if not JOIN_TABLES <= tables:
            problems.append(f"{name}: recorded rows touch only {sorted(tables)}")
    assert not problems, f"mailbox joins missing: {problems}"


def test_comms_ext_family_records_no_cli_case() -> None:
    cli = [
        str(case["name"])
        for case in _cases()
        if case.get("kind") == "cli" or str(case.get("ledger_key", "")).startswith("CLI ")
    ]
    assert not cli, f"{FAMILY} records CLI cases: {cli}"


def test_comms_ext_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, f"the {FAMILY} pin module is absent"
    assert sorted(pinned) == sorted(files), f"the {FAMILY} pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), f"{FAMILY} is not in the full pin"


def test_comms_ext_cases_pass_pilot_lint() -> None:
    policy = pilot_policy.load_policy()
    problems = {
        str(case["name"]): found
        for case in _cases()
        if (found := pilot_scan.lint_pilot_case(case, policy=policy))
    }
    assert not problems, f"{FAMILY} cases break the pilot lint: {problems}"


def test_comms_ext_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"{FAMILY} files name bundled definitions: {findings}"


def test_comms_ext_files_hold_no_refused_or_credential_shape() -> None:
    cases = _cases()
    files = pilot_family.family_files(cases, (FAMILY,))
    hits = pilot_scan.scan_dirs(files)
    assert not hits, f"{FAMILY} files hold refused shapes: {hits}"
    shapes = [
        f"{path.name}: {shape}"
        for path in files
        for shape in find_credential_shapes(path.read_text(encoding="utf-8"))
    ]
    assert not shapes, f"{FAMILY} files hold credential shapes: {shapes}"
    checkout = str(pilot_family.REPO_ROOT)
    leaked = [str(case["name"]) for case in cases if checkout in json.dumps(case)]
    assert not leaked, f"{FAMILY} cases name the checkout: {leaked}"
