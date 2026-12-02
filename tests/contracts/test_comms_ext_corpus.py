"""The comms_ext corpus: the communications behaviours the communications family left unrecorded.

The communications family records every comms route and tool, but twelve tools only as a refusal
and the inbound webhook only as a signature refusal. This family records, through the same
surfaces, the success of each of those tools, the webhook's challenge, ping, accepted and
redelivered branches, the attachment refusals, the operator-message recovery and decision-answer
joins, and the WebSocket ``communications_event`` push for each event kind Python emits. State
reaches each behaviour in ``MUST_RECORD`` (seeded channels, callers and identities, the loopback
provider edge, Python-written mailbox rows, Slack, Discord and Telegram webhook requests the
recorder signs at send time with the run's own keys, a Telegram decision click carrying the
callback token the daemon sent the edge, and a Teams inbound whose bearer the recorder issues
at send time under the run's own key set), so each needs a recorded case, and a row in the
family's cannot-record file never closes one.

Only a daemon-run pipeline step may compose a status report, so its success is recorded through
the pipeline run route: one case runs a synthetic pipeline, declared in the family file, whose
single step composes the report. That case is the one family case off the comms surfaces.

A Teams proactive send needs the conversation reference that only a verified inbound stores, so
its case first sends a Teams inbound whose bearer the family file declares as an issued token:
the provider edge serves the run's public key at the declared key set, and the token is issued
just before the seed leaves, so the case holds only the credential name.

``OWED`` is empty: every behaviour the family covers now has its case. A behaviour added to it
later, because it needs a send the recorder does not build yet, has no case and no
cannot-record row until its commit moves it into ``MUST_RECORD``. ``MAY_INDEX``, the behaviours a cannot-record row may close, is empty. The
compose_status_report forbidden refusal stays recorded. Every test
first requires the family's cases, so none passes on an absent corpus. The operator CLI rows are
recorded by the CLI family, so this family holds no CLI case.
"""

from __future__ import annotations

import json
import re
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from typing import Any
from urllib.parse import urlsplit

from tests.contracts import pilot_family, pilot_policy, pilot_scan, pilot_signing
from tests.contracts.comms.credential_scan import find_credential_shapes
from tests.contracts.comms.fake_edge import EDGE_DIR

FAMILY = "comms_ext"
BASE_FAMILY = "communications"
PIN = ("comms_ext", "COMMS_EXT")
SERVER = "gobby-communications"
FAMILY_POLICY = pilot_family.CONTRACTS_DIR / "family_policy" / f"{FAMILY}.json"
COMPOSE_TOOL = "compose_status_report"
# The one case that composes a report, through a synthetic pipeline run.
COMPOSE_CASE = "comms_ext_pipeline_compose_report"
PIPELINE_RUN_KEY = "HTTP POST /api/pipelines/run"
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
# How each decision answer's delivery ends: refused by the channel's current responder policy, or
# claimed and run as an agent turn.
DECISION_OUTCOMES: dict[str, str] = {
    "decision answer block": "blocked",
    "decision answer claim": "delivered",
}


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, f"the {FAMILY} corpus has no recorded case"
    return cases


def _success_item(tool: str) -> str:
    return f"MCP {SERVER}:{tool} success"


def _ws_item(event: str) -> str:
    return f"WS {WS_EVENT_TYPE} {event}"


def _join_item(behaviour: str) -> str:
    return f"comms {behaviour}"


def _family_rows() -> list[Any]:
    """The family file's cannot-record rows as written, or none while the file does not exist."""
    if not FAMILY_POLICY.is_file():
        return []
    document = json.loads(FAMILY_POLICY.read_text(encoding="utf-8"))
    rows = document.get("cannot_record", []) if isinstance(document, Mapping) else []
    return rows if isinstance(rows, list) else [rows]


def _row_problem(row: Any) -> str | None:
    """Why ``row`` is not in the pilot row shape (item, reason, owner), or None when it is."""
    if not isinstance(row, Mapping):
        return f"{row!r}: not a row"
    blank = [
        key
        for key in ("item", "reason", "owner")
        if not isinstance(row.get(key), str) or not row[key].strip()
    ]
    return f"{row.get('item')!r}: the row needs {blank}" if blank else None


def _family_cannot_record() -> dict[str, Mapping[str, Any]]:
    """The family file's well-formed cannot-record rows by item."""
    return {
        str(row["item"]): row
        for row in _family_rows()
        if isinstance(row, Mapping) and _row_problem(row) is None
    }


def _entry_problem(item: str, entries: Mapping[str, Mapping[str, Any]]) -> str | None:
    """Why ``item`` has neither a case nor a cannot-record row that may close it, or None.

    An owed behaviour without a case is expected until its later commit, so it has no problem
    here; the owed test holds it to no case and no row.
    """
    if item in OWED:
        return None
    if item in MUST_RECORD:
        return f"{item}: no case"
    if item not in MAY_INDEX:
        return f"{item}: no case, and no cannot-record row may close it"
    if item not in entries:
        return f"{item}: no case and no cannot-record entry"
    return None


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


def _accepted_count(case: Mapping[str, Any]) -> int:
    """The message count of an accepted webhook answer, or 0 for any other answer."""
    body = _response(case).get("body")
    accepted = (
        isinstance(body, Mapping)
        and set(body) == {"status", "messages"}
        and body.get("status") == "ok"
        and isinstance(body.get("messages"), int)
    )
    return int(body["messages"]) if accepted and isinstance(body, Mapping) else 0


def _stored_inbound(case: Mapping[str, Any]) -> list[Mapping[str, Any]]:
    """The inbound comms message rows the case added."""
    return [
        row
        for table, row in pilot_family.recorded_rows(case, "added")
        if table == "comms_messages" and row.get("direction") == "inbound"
    ]


def _is_accepted(case: Mapping[str, Any]) -> bool:
    """An accepted delivery stores each message it counts as one inbound row."""
    count = _accepted_count(case)
    return count >= 1 and len(_stored_inbound(case)) == count


def _seeds_same_delivery(case: Mapping[str, Any]) -> bool:
    """Whether a seed step delivered the case's own request body to its own path first."""
    request = case.get("request")
    if not isinstance(request, Mapping):
        return False
    return any(
        isinstance(step, Mapping)
        and isinstance(step.get("http"), Mapping)
        and step["http"].get("method") == request.get("method")
        and step["http"].get("path") == request.get("path")
        and step["http"].get("body") == request.get("body")
        for step in case.get("seed", []) or []
    )


def _is_redelivered(case: Mapping[str, Any]) -> bool:
    """A repeated delivery answers its count but stores no second row."""
    return (
        _seeds_same_delivery(case)
        and _accepted_count(case) >= 1
        and not _stored_inbound(case)
        and not _ws_frames(case)
    )


def _added(case: Mapping[str, Any], table: str) -> list[Mapping[str, Any]]:
    return [row for name, row in pilot_family.recorded_rows(case, "added") if name == table]


def _composes_report(case: Mapping[str, Any]) -> bool:
    """Whether ``case`` is the pipeline run whose completed step composed one report: the step's
    output names the report run, and that run's row was added for the requested project."""
    body = _response(case).get("body")
    request = pilot_family.request_body(case)
    if not (
        case.get("name") == COMPOSE_CASE
        and case.get("ledger_key") == PIPELINE_RUN_KEY
        and pilot_family.http_status(case) == 200
        and isinstance(body, Mapping)
        and body.get("status") == "completed"
        and isinstance(request, Mapping)
    ):
        return False
    steps = _added(case, "step_executions")
    runs = _added(case, "status_report_runs")
    if len(steps) != 1 or len(runs) != 1:
        return False
    output = steps[0].get("output_json")
    return (
        steps[0].get("status") == "completed"
        and isinstance(output, Mapping)
        and output.get("run_id") == runs[0].get("id")
        and output.get("mode") == runs[0].get("mode")
        and isinstance(output.get("nominal"), bool)
        and runs[0].get("project_id") == request.get("project_id")
    )


def _tool_succeeded(tool: str, cases: list[dict[str, Any]]) -> bool:
    """Whether some case records ``tool``'s success: the compose tool through its pipeline run,
    every other tool through its own MCP call."""
    if tool == COMPOSE_TOOL:
        return any(_composes_report(case) for case in cases)
    return any(
        c.get("ledger_key") == f"MCP {SERVER}:{tool}" and pilot_family.succeeded(c) for c in cases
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
    Behaviour(
        f"{WEBHOOK_KEY} redelivery stored once",
        lambda cases: [c for c in _keyed(cases, WEBHOOK_KEY, 200) if _is_redelivered(c)],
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


# Every behaviour the family covers: every webhook and attachment branch, every
# communications_event kind, the mailbox joins and the success of each refusal-only tool.
BEHAVIOURS = frozenset(
    {
        *(behaviour.item for behaviour in (*WEBHOOK_BEHAVIOURS, *ATTACHMENT_BEHAVIOURS)),
        *(_ws_item(event) for event in WS_EVENTS),
        *(_join_item(behaviour) for behaviour in JOIN_CASES),
        *(_success_item(tool) for tool in REFUSAL_ONLY_TOOLS),
    }
)
# The behaviours a later commit records, each needing a send the recorder does not build yet.
# Each has no case and no cannot-record row until that commit moves it to MUST_RECORD; none is
# owed now.
OWED: frozenset[str] = frozenset()
# The behaviours seeded state reaches, which only a recorded case covers.
MUST_RECORD = BEHAVIOURS - OWED
# The behaviours a family-file row may close: none.
MAY_INDEX: frozenset[str] = frozenset()


def _uncovered(behaviours: tuple[Behaviour, ...], cases: list[dict[str, Any]]) -> list[str]:
    entries = _family_cannot_record()
    return [
        problem
        for behaviour in behaviours
        if not behaviour.shows(cases)
        and (problem := _entry_problem(behaviour.item, entries)) is not None
    ]


def _captured_types(effect: Any) -> list[str]:
    """The frame types a WebSocket publish capture subscribes to, or none for another channel."""
    if not isinstance(effect, Mapping) or effect.get("channel") != "ws_publish":
        return []
    match = effect.get("match")
    types = match.get("types") if isinstance(match, Mapping) else None
    return [str(item) for item in types] if isinstance(types, list) else []


def _recorded_events(cases: list[dict[str, Any]]) -> set[str]:
    """The ``communications_event`` kinds the cases' WebSocket publish captures recorded."""
    return {str(frame.get("event")) for case in cases for frame in _ws_frames(case)}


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
    # Only the compose case runs off the comms surfaces, and only on the pipeline run route.
    outside = [
        str(case["name"])
        for case in _cases()
        if not COMMS_KEY.match(str(case.get("ledger_key", "")))
        and not (case["name"] == COMPOSE_CASE and case.get("ledger_key") == PIPELINE_RUN_KEY)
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
    entries = _family_cannot_record()
    missing = [
        problem
        for tool in REFUSAL_ONLY_TOOLS
        if not _tool_succeeded(tool, cases)
        and (problem := _entry_problem(_success_item(tool), entries)) is not None
    ]
    assert not missing, f"refusal-only tools without a success case: {missing}"
    compose_key = f"MCP {SERVER}:{COMPOSE_TOOL}"
    forbidden = [
        c
        for c in (*base, *cases)
        if c.get("ledger_key") == compose_key and _response(c).get("code") == "forbidden"
    ]
    assert forbidden, f"no case records the {COMPOSE_TOOL} forbidden refusal"


def test_compose_success_runs_a_declared_synthetic_pipeline_with_no_provider_request() -> None:
    composed = [case for case in _cases() if _composes_report(case)]
    assert len(composed) == 1, f"cases composing a report: {[c['name'] for c in composed]}"
    case = composed[0]
    pipeline = str((pilot_family.request_body(case) or {}).get("name"))
    document = json.loads(FAMILY_POLICY.read_text(encoding="utf-8"))
    step = {"kind": "pipeline_mcp_step", "pipeline": pipeline, "server": SERVER}
    assert pipeline in document.get("pipelines", []), f"{pipeline} is not a family pipeline"
    assert {**step, "tool": COMPOSE_TOOL} in document.get("daemon_side", []), (
        f"{FAMILY_POLICY.name} declares no compose step for {pipeline}"
    )
    assert pipeline not in pilot_family.bundled_definition_names(), f"{pipeline} is bundled"
    edge = [
        effect.get("recorded")
        for effect in case.get("side_effects", []) or []
        if isinstance(effect, Mapping) and effect.get("channel") == "provider_edge"
    ]
    assert edge == [[]], f"{COMPOSE_CASE} provider requests: {edge}"


def test_family_cannot_record_rows_close_no_must_record_behaviour() -> None:
    _cases()
    problems: list[str] = []
    for row in _family_rows():
        if (problem := _row_problem(row)) is not None:
            problems.append(problem)
            continue
        item = str(row["item"])
        if item in MUST_RECORD:
            problems.append(f"{item}: a must-record behaviour has a cannot-record row")
        elif item in OWED:
            problems.append(f"{item}: an owed behaviour has a cannot-record row")
        elif item not in MAY_INDEX:
            problems.append(f"{item}: names no behaviour a cannot-record row may close")
    assert not problems, f"{FAMILY_POLICY.name} cannot-record rows: {problems}"


def _owed_case_found(item: str, cases: list[dict[str, Any]]) -> bool:
    """Whether some case already shows the owed behaviour ``item``."""
    webhook = {behaviour.item: behaviour for behaviour in WEBHOOK_BEHAVIOURS}
    if item in webhook:
        return bool(webhook[item].shows(cases))
    events = {_ws_item(event): event for event in WS_EVENTS}
    if item in events:
        return events[item] in _recorded_events(cases)
    joins = {_join_item(behaviour): name for behaviour, name in JOIN_CASES.items()}
    if item in joins:
        return any(str(case["name"]) == joins[item] for case in cases)
    tools = {_success_item(tool): tool for tool in REFUSAL_ONLY_TOOLS}
    return _tool_succeeded(tools[item], cases)


def test_owed_behaviours_have_no_case_and_no_row_until_their_commit() -> None:
    cases = _cases()
    assert OWED <= BEHAVIOURS, f"owed items the family does not cover: {sorted(OWED - BEHAVIOURS)}"
    assert not OWED & MUST_RECORD, f"items both owed and must-record: {sorted(OWED & MUST_RECORD)}"
    recorded = [item for item in sorted(OWED) if _owed_case_found(item, cases)]
    assert not recorded, (
        f"owed behaviours that now have a case; move them to MUST_RECORD: {recorded}"
    )
    rows = sorted(OWED & set(_family_cannot_record()))
    assert not rows, f"owed behaviours closed by a cannot-record row: {rows}"


def test_entry_problem_refuses_a_row_for_an_item_outside_may_index() -> None:
    item = "MCP gobby-communications:corpus_unlisted_tool success"
    row = {"item": item, "reason": "corpus reason", "owner": "corpus owner"}
    assert item not in MUST_RECORD | OWED | MAY_INDEX, "the probe item names a listed behaviour"

    problem = _entry_problem(item, {item: row})

    assert problem == f"{item}: no case, and no cannot-record row may close it", (
        "a family row closed a behaviour outside MAY_INDEX"
    )


def test_owed_webhook_branches_are_absent_and_the_rest_are_recorded() -> None:
    cases = _cases()
    wrong: list[str] = []
    for behaviour in WEBHOOK_BEHAVIOURS:
        # An owed branch is not recorded yet, so it holds exactly no case.
        expected = behaviour.item not in OWED
        shown = bool(behaviour.shows(cases))
        if shown != expected:
            wrong.append(f"{behaviour.item}: recorded {shown}, expected {expected}")
    assert not wrong, f"webhook branches in the wrong state: {wrong}"


def _signature_shape(declaration: Mapping[str, Any]) -> tuple[Any, ...]:
    """What a signer computes, apart from the header names and the key it uses."""
    return (
        declaration.get("kind"),
        declaration.get("signs"),
        declaration.get("value"),
        declaration.get("encoding"),
        "timestamp_header" in declaration,
    )


def test_webhook_requests_are_signed_at_send_time_and_never_in_a_case() -> None:
    cases = _cases()
    document = json.loads(FAMILY_POLICY.read_text(encoding="utf-8"))
    declared = document.get("signed_headers", {})
    route = WEBHOOK_KEY.removeprefix("HTTP ")
    webhook = [entry for entry in declared.values() if entry.get("route") == route]
    assert webhook, f"{FAMILY_POLICY.name} declares no signed header on {route}"
    vectors = json.loads(pilot_signing.VECTORS_PATH.read_text(encoding="utf-8"))["vectors"]
    shapes = {_signature_shape(vector["declaration"]) for vector in vectors}
    unpinned = [entry["header"] for entry in webhook if _signature_shape(entry) not in shapes]
    assert not unpinned, f"signed headers no shared vector pins for the Rust replay: {unpinned}"
    names = {
        str(name).lower()
        for entry in webhook
        for name in (entry.get("header"), entry.get("timestamp_header"))
        if name
    }
    written = [
        str(case["name"])
        for case in cases
        if case.get("ledger_key") == WEBHOOK_KEY
        for headers in (
            (case.get("request") or {}).get("headers") or {},
            *(
                (step.get("http") or {}).get("headers") or {}
                for step in case.get("seed", []) or []
                if isinstance(step, Mapping)
            ),
        )
        if names & {str(name).lower() for name in headers}
    ]
    assert not written, f"webhook cases write a signed header the sender computes: {written}"


def test_interaction_ping_reaches_a_startup_discord_channel_through_an_ed25519_signer() -> None:
    pings = [c for c in _keyed(_cases(), WEBHOOK_KEY, 200) if _is_ping(c)]
    assert pings, "no case records the interaction ping"
    startup = pilot_family.startup(FAMILY)
    channels = {str(row["name"]): row for row in startup.get("channels", []) or []}
    prefix = "/api/comms/webhooks/"
    targets = [
        str((case.get("request") or {}).get("path", "")).removeprefix(prefix) for case in pings
    ]
    wrong = [name for name in targets if channels.get(name, {}).get("channel_type") != "discord"]
    assert not wrong, f"interaction pings sent to channels that are not startup Discord: {wrong}"
    gateway_on = [
        name for name in targets if channels[name]["config"].get("enable_gateway") is not False
    ]
    assert not gateway_on, f"startup Discord channels that open the provider gateway: {gateway_on}"
    document = json.loads(FAMILY_POLICY.read_text(encoding="utf-8"))
    route = WEBHOOK_KEY.removeprefix("HTTP ")
    secrets = [
        str(entry.get("secret"))
        for entry in document.get("signed_headers", {}).values()
        if entry.get("route") == route and entry.get("kind") == "ed25519"
    ]
    assert secrets, f"{FAMILY_POLICY.name} declares no Ed25519 signer on {route}"
    declared = set(startup.get("secrets", []) or [])
    assert set(secrets) <= declared, f"Ed25519 signer secrets the startup never seeds: {secrets}"
    sql = "\n".join(
        (pilot_family.V3_DIR / "seeds" / str(name)).read_text(encoding="utf-8")
        for name in startup.get("sql", []) or []
    )
    pointed = {
        match.group(2): match.group(1)
        for match in re.finditer(
            r"SET\s+webhook_secret\s*=\s*'\$secret:([^']+)'\s+WHERE\s+id\s*=\s*'([^']+)'", sql
        )
    }
    unpointed = [
        name for name in targets if pointed.get(str(channels[name]["id"])) not in set(secrets)
    ]
    assert not unpointed, f"Discord channels whose webhook secret is not the signer: {unpointed}"


PROACTIVE_CASE = "comms_ext_mcp_send_proactive_message_ok"
TEAMS_EDGE = EDGE_DIR / "teams.json"


def _https_host(url: Any) -> str | None:
    """The host of an https URL, or None for anything else."""
    parts = urlsplit(str(url))
    return parts.hostname if parts.scheme == "https" else None


def test_the_teams_inbound_bearer_is_issued_for_the_seeded_channel_on_edge_hosts() -> None:
    by_name = {str(case["name"]): case for case in _cases()}
    case = by_name.get(PROACTIVE_CASE)
    assert case is not None, f"no case {PROACTIVE_CASE}"
    assert _tool_succeeded("send_proactive_message", [case]), f"{PROACTIVE_CASE} did not succeed"
    edge_hosts = set(json.loads(TEAMS_EDGE.read_text(encoding="utf-8"))["hosts"])
    declared = json.loads(FAMILY_POLICY.read_text(encoding="utf-8")).get("issued_tokens", {})
    seeds = [
        step["http"]
        for step in case.get("seed", []) or []
        if isinstance(step, Mapping) and isinstance(step.get("http"), Mapping)
    ]
    channel = next(seed for seed in seeds if seed.get("path") == "/api/comms/channels")
    inbound = next(
        seed for seed in seeds if str(seed.get("path")).startswith("/api/comms/webhooks/")
    )
    label = str(inbound.get("credential", "")).removeprefix("issued:")
    assert label in declared, f"{PROACTIVE_CASE} inbound names no declared issued token"
    declaration = declared[label]
    problems: list[str] = []
    if declaration.get("route") != WEBHOOK_KEY.removeprefix("HTTP "):
        problems.append("the issued token is declared off the webhook route")
    if declaration.get("claims", {}).get("aud") != channel["body"]["secrets"]["app_id"]:
        problems.append("the token audience is not the seeded channel's app id")
    if _https_host(declaration.get("key_set")) not in edge_hosts:
        problems.append("the key set is not an https URL on a Teams edge host")
    if _https_host(inbound["body"].get("serviceUrl")) not in edge_hosts:
        problems.append("the inbound serviceUrl is not an https URL on a Teams edge host")
    if any(
        "authorization" in {str(name).lower() for name in seed.get("headers") or {}}
        for seed in seeds
    ):
        problems.append("a seed writes an Authorization header the sender issues")
    captured = {
        str(request.get("host"))
        for effect in case.get("side_effects", []) or []
        if isinstance(effect, Mapping) and effect.get("channel") == "provider_edge"
        for request in effect.get("recorded") or []
    }
    # The capture holds only requests that reached the edge: this checks the recorded
    # activities POST, and a request routed elsewhere would be absent, not reported.
    if not captured or not captured <= edge_hosts:
        problems.append("the captured proactive requests are not all on Teams edge hosts")
    assert not problems, f"{PROACTIVE_CASE}: {problems}"


def test_attachment_refusals_are_recorded() -> None:
    problems = _uncovered(ATTACHMENT_BEHAVIOURS, _cases())
    assert not problems, f"attachment refusals missing: {problems}"


def test_each_communications_event_kind_records_its_push() -> None:
    cases = _cases()
    events = _recorded_events(cases)
    missing = [event for event in WS_EVENTS if event not in events and _ws_item(event) not in OWED]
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
        if _join_item(behaviour) in OWED:
            continue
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


def _click_placeholder_bound_by_a_seed(case: Mapping[str, Any]) -> bool:
    """Whether the case's click carries a placeholder an earlier seed captured from the edge."""
    body = pilot_family.request_body(case)
    query = body.get("callback_query") if isinstance(body, Mapping) else None
    data = query.get("data") if isinstance(query, Mapping) else None
    captured = {
        str(placeholder)
        for step in case.get("seed", []) or []
        if isinstance(step, Mapping) and isinstance(step.get("http"), Mapping)
        for placeholder in ((step["http"].get("capture_edge") or {}).get("fields") or {}).values()
    }
    return isinstance(data, str) and data in captured


def test_decision_answers_close_their_delivery_from_a_captured_click() -> None:
    by_name = {str(case["name"]): case for case in _cases()}
    problems: list[str] = []
    for behaviour, outcome in DECISION_OUTCOMES.items():
        name = JOIN_CASES[behaviour]
        case = by_name.get(name)
        if case is None:
            problems.append(f"{behaviour}: no case {name}")
            continue
        if case.get("ledger_key") != WEBHOOK_KEY or not _click_placeholder_bound_by_a_seed(case):
            problems.append(f"{name}: not a webhook click with a token a seed captured")
        answers = [
            row
            for row in _added(case, "comms_messages")
            if isinstance(row.get("metadata_json"), Mapping)
            and row["metadata_json"].get("answer_delivery") == "responder"
        ]
        outcomes = [row["metadata_json"].get("answer_outcome") for row in answers]
        if outcomes != [outcome]:
            problems.append(f"{name}: responder answers end {outcomes}, expected [{outcome!r}]")
        claimed = [row for row in answers if "answer_epoch" in row["metadata_json"]]
        if bool(claimed) != (outcome == "delivered"):
            problems.append(f"{name}: a claim epoch is stamped on {len(claimed)} answers")
        deliveries = _added(case, "inter_session_messages")
        if len(deliveries) != 1 or deliveries[0].get("delivered_at") is None:
            problems.append(f"{name}: the answer's mailbox row is not closed: {deliveries}")
    assert not problems, f"decision answers in the wrong state: {problems}"
    startup = pilot_family.startup(FAMILY)
    assert startup.get("fake_agents"), f"the {FAMILY} claim turn would reach a real agent CLI"
    document = json.loads(FAMILY_POLICY.read_text(encoding="utf-8"))
    tokens = {
        str(entry.get("secret"))
        for entry in document.get("signed_headers", {}).values()
        if entry.get("kind") == "static_token"
    }
    assert tokens, f"{FAMILY_POLICY.name} declares no static webhook token"
    unseeded = sorted(tokens - set(startup.get("secrets", []) or []))
    assert not unseeded, f"static webhook tokens the startup never seeds: {unseeded}"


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
