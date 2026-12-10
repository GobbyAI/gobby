"""The agents MCP corpus: messaging, attachments, message reads, coordination waits, teams and
recipient admission between synthetic definitions.

Every test reads the committed corpus. Each one first requires the family's cases to exist, so
none passes on an absent corpus, and each required set is built from the tool inventory of
``family_policy/agents_mcp.json``, from ``agents_mcp_definitions.json`` or from a table in this
file, never from the recorded cases, so a test cannot pass on an empty subset. An item the daemon
cannot reach is satisfied only by a ``cannot_record`` row of the family file that names it, in
``item`` or in ``rows``:

- a tool row as its ledger key, ``MCP <server>:<tool>``;
- the injected fault of a tool row as ``fault MCP <server>:<tool>``;
- a refusal of a tool as ``<tool> <item>`` (the items of ``REFUSALS``);
- a send to one target kind as ``send_message target <kind>``, one wake value as
  ``send_message wake <json value>`` (the omitted wake as ``send_message wake null``), the
  fanout that withholds a recipient as
  ``send_message fanout withheld``, a stored attachment as ``send_attachment stored``, the
  inbox direction alias as ``get_inter_session_messages direction inbox`` and a team-scoped seat
  check as ``check_runbook_seats team``;
- a sender and recipient pair as ``recipient_admission <sender> <recipient>``.

A free-text row that names none of these satisfies nothing. The direct ``admit_team`` refusal
is never exempt. Synthetic definitions only: the one bundled name the startup may declare is
``default``. No case spawns, signals or composes into a terminal; those vectors are in-process.
"""

from __future__ import annotations

import copy
import hashlib
import json
import re
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.workflows.agent_models import ALL_CAPABILITIES, AgentDefinitionBody
from tests.contracts import pilot_family, pilot_policy, pilot_scan, pilot_time_gate

FAMILY = "agents_mcp"
FAMILY_FILE = pilot_family.CONTRACTS_DIR / "family_policy" / f"{FAMILY}.json"
DEFINITIONS_FILE = pilot_family.CONTRACTS_DIR / f"{FAMILY}_definitions.json"
# One sha256 per tool of the inventory over its recorded schema; see schema_hash.
HASH_FILE = pilot_family.CONTRACTS_DIR / f"{FAMILY}_schema_hashes.json"
PIN = (FAMILY, "AGENTS_MCP")
# The second time-gate tuple, holding this corpus's own replay targets.
TIME_TARGETS = "SESSIONS_AGENTS_TARGETS"
FAULT_PREFIX = f"{FAMILY}_fault_"
SCHEMA_FIELDS = ("name", "description", "inputSchema")
SERVER = "gobby-agents"
SEND = (SERVER, "send_message")
ATTACH = (SERVER, "send_attachment")
READS = (
    (SERVER, "get_attachment"),
    (SERVER, "get_inter_session_message"),
    (SERVER, "get_inter_session_messages"),
)
WAIT = (SERVER, "wait_for_coordination")
ADMIT = (SERVER, "admit_team")
SEATS = (SERVER, "check_runbook_seats")
MESSAGES_TABLE = "inter_session_messages"
ATTACHMENTS_TABLE = "inter_session_attachments"
WAITS_TABLE = "coordination_waits"
# A refusal item matches a case by its answer's error code, or by a fragment of its error text
# where the tool answers with no code.
CODE, TEXT = "code", "text"
REFUSALS: dict[tuple[str, str], dict[str, tuple[str, str]]] = {
    SEND: {
        "empty_content": (TEXT, "content is required."),
        "target_required": (CODE, "target_required"),
        "target_id_forbidden": (CODE, "target_id_forbidden"),
        "target_id_required": (CODE, "target_id_required"),
        "send_message_sender_mismatch": (CODE, "send_message_sender_mismatch"),
        "project_scope_forbidden": (CODE, "project_scope_forbidden"),
        "project_scope_required": (CODE, "project_scope_required"),
        "invalid_message_target": (CODE, "invalid_message_target"),
        "message_recipient_not_allowed": (CODE, "message_recipient_not_allowed"),
        "no_recipients": (CODE, "no_recipients"),
    },
    ATTACH: {
        "attachment_invalid_filename": (CODE, "attachment_invalid_filename"),
        "attachment_invalid_media_type": (CODE, "attachment_invalid_media_type"),
        "attachment_empty": (CODE, "attachment_empty"),
        "attachment_too_large": (CODE, "attachment_too_large"),
    },
    READS[0]: {
        "missing_session_context": (CODE, "missing_session_context"),
        "attachment_not_found": (CODE, "attachment_not_found"),
    },
    READS[1]: {
        "missing_session_context": (CODE, "missing_session_context"),
        "message_not_found": (CODE, "message_not_found"),
        "message_access_denied": (CODE, "message_access_denied"),
    },
    READS[2]: {"invalid_direction": (CODE, "invalid_direction")},
    WAIT: {
        "no_session_services": (TEXT, "Coordination waits require active session services"),
        "headless_agent_run": (CODE, "headless_agent_run"),
        "condition_count": (TEXT, "Provide exactly one of coordination_key"),
        "owner_required": (TEXT, "owner_session is required"),
        "no_parent": (TEXT, "has no parent to reply"),
        "background_with_owner": (TEXT, "Omit owner_session with background_task_id"),
        "key_length": (TEXT, "coordination_key must contain"),
        "statuses_invalid": (TEXT, "statuses must be a nonempty set"),
        "timeout_range": (TEXT, "timeout must be greater than zero"),
        "owner_self": (TEXT, "The coordination owner must be another session"),
        "owner_missing": (TEXT, "Coordination owner session does not exist"),
    },
    ADMIT: {"team_caller_invalid": (CODE, "team_caller_invalid")},
    SEATS: {"runbook_seat_refused": (CODE, "runbook_seat_refused")},
}
TARGET_KINDS = ("session", "agent", "parent", "project", "global")
FANOUT_KINDS = ("project", "global")
# The wake argument's three forms: omitted, and each explicit value.
WAKE_VALUES: tuple[bool | None, ...] = (None, True, False)
INBOX_ALIAS = "inbox"
WAITING = "waiting"
TEAM_CALLER_INVALID = "team_caller_invalid"
# A case tag ``scope:recipient_admission:<sender>:<recipient>`` (the corpus tag vocabulary admits
# only its listed prefixes, so the label sits under ``scope``) names the definitions of its caller
# and its one recipient; the two words below stand for the operator's own terminal as sender and
# for a recipient whose definition does not resolve.
SCOPE_PREFIX = "scope"
ADMISSION_TAG = "recipient_admission"
OPERATOR = "operator"
UNRESOLVED = "unresolved"
RECIPIENT_REFUSED = "message_recipient_not_allowed"
# The operator's terminal runs the one system definition and has no agent run.
OPERATOR_AGENT = "default"
SESSION_PLACEHOLDER = re.compile(r"@session_id:([^@]+)@")


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, "the agents_mcp corpus has no recorded case"
    return cases


def _family_file() -> dict[str, Any]:
    document: dict[str, Any] = json.loads(FAMILY_FILE.read_text())
    return document


def _definitions() -> list[dict[str, Any]]:
    document = json.loads(DEFINITIONS_FILE.read_text())
    assert isinstance(document, list) and document, f"{DEFINITIONS_FILE.name} lists nothing"
    return [dict(entry) for entry in document]


def _effective() -> Mapping[str, Any]:
    policy = pilot_policy.load_policy()
    return pilot_policy.effective_policy(policy, pilot_policy.load_family_policies(policy=policy))


def _tools() -> list[tuple[str, str]]:
    tools = [
        (str(entry["server"]), str(entry["tool"]))
        for entries in _family_file().get("tools", {}).values()
        for entry in entries
    ]
    assert tools, "the agents_mcp family file lists no tool"
    return tools


def _row(tool: tuple[str, str]) -> str:
    return f"MCP {tool[0]}:{tool[1]}"


def _exempt_names() -> set[str]:
    """Every entry a cannot-record row of the family file names, in its item or its rows."""
    named: set[str] = set()
    for row in _family_file().get("cannot_record", []):
        named.add(str(row.get("item")))
        named.update(str(item) for item in row.get("rows", []) or [])
    return named


def _invocation_arguments(case: Mapping[str, Any]) -> Mapping[str, Any]:
    invocation = case.get("invocation")
    arguments = invocation.get("arguments") if isinstance(invocation, Mapping) else None
    return arguments if isinstance(arguments, Mapping) else {}


def _arguments(case: Mapping[str, Any]) -> Mapping[str, Any]:
    """The arguments the called tool receives, under the proxy's ``call_tool`` or direct."""
    arguments = _invocation_arguments(case)
    if case["invocation"].get("tool") != "call_tool":
        return arguments
    inner = arguments.get("arguments")
    return inner if isinstance(inner, Mapping) else {}


def _schema_target(case: Mapping[str, Any]) -> tuple[str, str] | None:
    """The (server, tool) a ``get_tool_schema`` discovery case asks for."""
    if not pilot_family.is_discovery_case(case):
        return None
    if case["invocation"].get("tool") != "get_tool_schema":
        return None
    arguments = _invocation_arguments(case)
    return str(arguments.get("server_name")), str(arguments.get("tool_name"))


def _called(case: Mapping[str, Any]) -> tuple[str, str] | None:
    """The (server, tool) a case calls, directly or through the proxy's ``call_tool``."""
    invocation = case.get("invocation")
    if case.get("kind") != "mcp" or not isinstance(invocation, Mapping):
        return None
    if pilot_family.is_discovery_case(case):
        return None
    server, tool = str(invocation.get("server")), str(invocation.get("tool"))
    if (server, tool) == ("gobby", "call_tool"):
        arguments = _invocation_arguments(case)
        return str(arguments.get("server_name")), str(arguments.get("tool_name"))
    return server, tool


def _answer(case: Mapping[str, Any]) -> Any:
    """The tool answer of an MCP case: a REST body (the ``result`` the REST wrapper puts under a
    success, the flat body of a failure), or a JSON-RPC result's structured or text content."""
    response = case.get("response")
    if not (isinstance(response, Mapping) and "jsonrpc" in response):
        if isinstance(response, Mapping) and response.get("success") is True:
            return response.get("result")
        return response
    result = response.get("result")
    if not isinstance(result, Mapping):
        return result
    if "structuredContent" in result:
        return result["structuredContent"]
    for item in result.get("content") or []:
        text = item.get("text") if isinstance(item, Mapping) else None
        if isinstance(text, str):
            try:
                return json.loads(text)
            except ValueError:
                return text
    return result


def _schema_tool(case: Mapping[str, Any]) -> Mapping[str, Any] | None:
    answer = _answer(case)
    tool = answer.get("tool") if isinstance(answer, Mapping) else None
    return tool if isinstance(tool, Mapping) else None


def schema_hash(tool: Mapping[str, Any]) -> str:
    """The sha256 of a recorded schema: its name, description and inputSchema as JSON with
    sorted keys, compact separators and UTF-8 text."""
    body = {field: tool.get(field) for field in SCHEMA_FIELDS}
    text = json.dumps(body, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def _schema_cases(cases: list[dict[str, Any]]) -> dict[tuple[str, str], dict[str, Any]]:
    found: dict[tuple[str, str], dict[str, Any]] = {}
    for case in cases:
        target = _schema_target(case)
        if target is not None and target not in found:
            found[target] = case
    return found


def _calls(cases: list[dict[str, Any]], *tools: tuple[str, str]) -> list[dict[str, Any]]:
    return [
        case
        for case in cases
        if case.get("target", "front_door") != "backend" and _called(case) in tools
    ]


def _error_code(case: Mapping[str, Any]) -> str | None:
    answer = _answer(case)
    code = answer.get("error_code") if isinstance(answer, Mapping) else None
    return code if isinstance(code, str) else None


def _error_text(case: Mapping[str, Any]) -> str:
    answer = _answer(case)
    error = answer.get("error") if isinstance(answer, Mapping) else None
    return error if isinstance(error, str) else ""


def _refused(case: Mapping[str, Any]) -> bool:
    """Whether a case shows a refusal: an error envelope, an error code or a failed answer."""
    answer = _answer(case)
    if _called(case) == (SERVER, "evaluate_spawn") and isinstance(answer, Mapping):
        return answer.get("can_spawn") is False or not pilot_family.succeeded(case)
    return not pilot_family.succeeded(case) or _error_code(case) is not None


def _matches(case: Mapping[str, Any], matcher: tuple[str, str]) -> bool:
    kind, value = matcher
    if not _refused(case):
        return False
    return _error_code(case) == value if kind == CODE else value in _error_text(case)


def _compared(case: Mapping[str, Any], table: str) -> bool:
    return any(
        isinstance(entry, Mapping) and entry.get("table") == table
        for entry in case.get("db_delta", []) or []
    )


def _added(case: Mapping[str, Any], table: str) -> int:
    return sum(1 for name, _ in pilot_family.recorded_rows(case, "added") if name == table)


def _delivered(case: Mapping[str, Any]) -> bool:
    """A send that succeeded and stored at least one message row."""
    return not _refused(case) and _added(case, MESSAGES_TABLE) > 0


def _sends_wake(case: Mapping[str, Any], value: bool | None) -> bool:
    """Whether a case sends this wake form: no wake argument for None, else that exact value."""
    arguments = _arguments(case)
    if value is None:
        return "wake" not in arguments
    return arguments.get("wake") is value


def _team_seeded(case: Mapping[str, Any]) -> bool:
    return any(isinstance(step, Mapping) and "team" in step for step in case.get("seed") or [])


def _admission_tags(case: Mapping[str, Any]) -> list[tuple[str, str]]:
    pairs: list[tuple[str, str]] = []
    for tag in case.get("tags") or []:
        parts = str(tag).split(":")
        if len(parts) == 4 and parts[:2] == [SCOPE_PREFIX, ADMISSION_TAG]:
            pairs.append((parts[2], parts[3]))
    return pairs


def _admits(sender: str, recipient: str, definitions: Mapping[str, Mapping[str, Any]]) -> bool:
    """Whether the recipient's definition admits the sender's capabilities: the operator's own
    terminal always sends, an unresolved recipient admits no other sender, a recipient that
    lists no sender capability admits every sender, and the wildcard holds every capability."""
    if sender == OPERATOR:
        return True
    if recipient == UNRESOLVED:
        return False
    required = list(definitions[recipient].get("message_sender_capabilities") or [])
    if not required:
        return True
    held = set(definitions[sender].get("capabilities") or [])
    return ALL_CAPABILITIES in held or any(capability in held for capability in required)


def _admission_pairs() -> dict[tuple[str, str], bool]:
    """Each required (sender, recipient) pair and whether the recipient admits the sender.

    Every definition and the operator send to every recipient that lists sender capabilities;
    each definition one of those refuses also sends to an open recipient (no capability of its
    own and none required) and to an unresolved recipient.
    """
    definitions = {str(entry["name"]): entry for entry in _definitions()}
    restricted = [n for n, d in definitions.items() if d.get("message_sender_capabilities")]
    assert restricted, f"{DEFINITIONS_FILE.name} holds no recipient that lists sender capabilities"
    opened = [
        n
        for n, d in definitions.items()
        if not d.get("message_sender_capabilities") and not d.get("capabilities")
    ]
    assert opened, f"{DEFINITIONS_FILE.name} holds no open recipient"
    pairs: dict[tuple[str, str], bool] = {}
    for recipient in restricted:
        for sender in [*definitions, OPERATOR]:
            if sender != recipient:
                pairs[(sender, recipient)] = _admits(sender, recipient, definitions)
    refused = sorted({sender for (sender, _), admitted in pairs.items() if not admitted})
    for sender in refused:
        for recipient in [*(n for n in opened if n != sender), UNRESOLVED]:
            pairs[(sender, recipient)] = _admits(sender, recipient, definitions)
    return pairs


def _route_known(policy: Mapping[str, Any], method: str, path: str) -> bool:
    return any(
        pair.get("method") in (method, "*") and pilot_policy.route_matches(pair["route"], path)
        for pairs in policy.get("routes", {}).values()
        for pair in pairs
    )


def test_agents_mcp_family_in_manifest() -> None:
    cases = _cases()
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        "the manifest does not declare the agents_mcp family as a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "the agents_mcp family is not shared"
    wrong = [c["name"] for c in cases if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"agents_mcp cases outside the family prefix: {wrong}"


def test_agents_mcp_definitions_synthetic_and_inventory_holds(tmp_path: Path) -> None:
    _cases()
    entry = pilot_family.startup(FAMILY)
    agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
    foreign = [name for name in agents if name != "default" and not name.startswith("synthetic-")]
    assert not foreign, f"agents_mcp startup agents that are not synthetic: {foreign}"
    for agent in agents.values():
        AgentDefinitionBody.model_validate(agent["definition"])
    for kind in ("rules", "pipelines"):
        names = pilot_family.definition_names(entry, kind)
        wrong = sorted(name for name in names if not name.startswith("synthetic-"))
        assert not wrong, f"agents_mcp startup {kind} that are not synthetic: {wrong}"
    check = pilot_family.check_inventory(entry, tmp_path)
    assert check.undeclared == (), (
        f"undeclared rows after the agents_mcp startup: {check.undeclared}"
    )
    assert check.control_flagged, "the inventory check misses an undeclared row"


def test_startup_declares_each_synthetic_recipient_definition() -> None:
    _cases()
    agents = {
        str(a["name"]): a["definition"]
        for a in pilot_family.definitions(pilot_family.startup(FAMILY), "agents")
    }
    wrong: list[str] = []
    for expected in _definitions():
        name = str(expected["name"])
        declared = agents.get(name)
        if declared is None:
            wrong.append(f"{name}: not declared")
            continue
        for field in ("capabilities", "message_sender_capabilities"):
            if sorted(declared.get(field) or []) != sorted(expected.get(field) or []):
                wrong.append(f"{name}: {field} differs from {DEFINITIONS_FILE.name}")
    assert not wrong, f"synthetic recipient definitions the startup lacks: {wrong}"


def test_every_agents_tool_schema_recorded() -> None:
    schemas = _schema_cases(_cases())
    missing: list[str] = []
    for tool in _tools():
        case = schemas.get(tool)
        if case is None:
            missing.append(f"{tool[0]}:{tool[1]}: no schema case")
            continue
        recorded = _schema_tool(case)
        if not pilot_family.succeeded(case) or recorded is None:
            missing.append(f"{case['name']}: the schema answer holds no tool")
        elif recorded.get("name") != tool[1] or not isinstance(recorded.get("inputSchema"), dict):
            missing.append(f"{case['name']}: the answer is not {tool[1]}'s input schema")
    assert not missing, f"agents tools without their recorded input schema: {missing}"


def test_schema_cases_precede_every_tool_call() -> None:
    cases = _cases()
    first_call = next((i for i, case in enumerate(cases) if _called(case) is not None), None)
    assert first_call is not None, "no agents_mcp case calls a tool"
    late = [str(case["name"]) for case in cases[first_call:] if _schema_target(case) is not None]
    assert not late, f"schema cases recorded after a tool call changed the run: {late}"


def _hash_entries() -> list[tuple[str, str]]:
    """The hash file's ``(tool, sha256)`` pairs, in file order.

    The file is a list of ``{"tool": "<server>:<tool>", "sha256": "<hex>"}`` entries, so no
    object key holds a tool name next to its digest.
    """
    assert HASH_FILE.is_file(), f"{HASH_FILE.name} is absent"
    document = json.loads(HASH_FILE.read_text())
    assert isinstance(document, list), f"{HASH_FILE.name} is not a list of hash entries"
    entries: list[tuple[str, str]] = []
    for index, entry in enumerate(document):
        assert isinstance(entry, Mapping) and set(entry) == {"tool", "sha256"}, (
            f"{HASH_FILE.name} entry {index} is not exactly a tool and its sha256"
        )
        tool, digest = entry["tool"], entry["sha256"]
        assert isinstance(tool, str) and isinstance(digest, str), (
            f"{HASH_FILE.name} entry {index} holds a non-string tool or sha256"
        )
        entries.append((tool, digest))
    return entries


def test_schema_hashes_cover_and_match_every_tool() -> None:
    schemas = _schema_cases(_cases())
    entries = _hash_entries()
    tools = [tool for tool, _ in entries]
    assert tools == sorted(set(tools)), f"{HASH_FILE.name} entries are unsorted or repeated"
    expected = {f"{server}:{tool}" for server, tool in _tools()}
    assert set(tools) == expected, (
        f"schema hashes missing {sorted(expected - set(tools))}, "
        f"extra {sorted(set(tools) - expected)}"
    )
    hashes = dict(entries)
    wrong: list[str] = []
    for tool in _tools():
        case = schemas.get(tool)
        recorded = _schema_tool(case) if case is not None else None
        if recorded is None:
            wrong.append(f"{tool[0]}:{tool[1]}: no recorded schema to hash")
        elif hashes.get(f"{tool[0]}:{tool[1]}") != schema_hash(recorded):
            wrong.append(f"{tool[0]}:{tool[1]}: the hash differs from its recorded schema")
    assert not wrong, f"schema hashes that do not match the recordings: {wrong}"


def test_every_agents_tool_has_success_and_refusal() -> None:
    cases = _cases()
    exempt = _exempt_names()
    missing: list[str] = []
    for tool in _tools():
        if _row(tool) in exempt:
            continue
        outcomes = {not _refused(case) for case in _calls(cases, tool)}
        if not {True, False} <= outcomes:
            missing.append(_row(tool))
    assert not missing, f"agents tools without a success and a refusal case: {missing}"


def test_every_agents_tool_fault_recorded_or_named_and_refused() -> None:
    cases = _cases()
    exempt = _exempt_names()
    faults = [case for case in cases if str(case["name"]).startswith(FAULT_PREFIX)]
    missing = [
        _row(tool)
        for tool in _tools()
        if not _calls(faults, tool) and f"fault {_row(tool)}" not in exempt
    ]
    assert not missing, f"agents tools without an injected fault case or its row: {missing}"
    served = [str(case["name"]) for case in faults if not _refused(case)]
    assert not served, f"agents_mcp fault cases answered as a success: {served}"


def test_every_agents_tool_refusal_recorded_or_named() -> None:
    cases = _cases()
    exempt = _exempt_names()
    missing: list[str] = []
    for tool, items in REFUSALS.items():
        calls = _calls(cases, tool)
        for item, matcher in items.items():
            if any(_matches(case, matcher) for case in calls):
                continue
            if tool == ADMIT or f"{tool[1]} {item}" not in exempt:
                missing.append(f"{tool[1]} {item}")
    assert not missing, f"agents tool refusals neither recorded nor named: {missing}"


def test_send_refusals_store_no_message_or_attachment() -> None:
    refused = [case for case in _calls(_cases(), SEND, ATTACH) if _refused(case)]
    assert refused, "no send_message or send_attachment refusal is recorded"
    wrong: list[str] = []
    for case in refused:
        for table in (MESSAGES_TABLE, ATTACHMENTS_TABLE):
            if not _compared(case, table):
                wrong.append(f"{case['name']}: no {table} delta is compared")
            elif _added(case, table):
                wrong.append(f"{case['name']}: adds {_added(case, table)} {table} rows")
    assert not wrong, f"send refusals that store a message or a document: {wrong}"


def test_every_send_target_kind_delivered_or_named() -> None:
    sends = _calls(_cases(), SEND)
    exempt = _exempt_names()
    missing = [
        kind
        for kind in TARGET_KINDS
        if not any(_arguments(c).get("target") == kind and _delivered(c) for c in sends)
        and f"send_message target {kind}" not in exempt
    ]
    assert not missing, f"send_message target kinds with no delivered case or row: {missing}"


def test_every_wake_form_delivered_or_named() -> None:
    sends = _calls(_cases(), SEND)
    exempt = _exempt_names()
    missing = [
        json.dumps(value)
        for value in WAKE_VALUES
        if not any(_delivered(case) and _sends_wake(case, value) for case in sends)
        and f"send_message wake {json.dumps(value)}" not in exempt
    ]
    assert not missing, f"send_message wake forms with no delivered case or row: {missing}"


def test_fanout_withholds_a_refused_recipient_or_named() -> None:
    withheld: list[str] = []
    for case in _calls(_cases(), SEND):
        answer = _answer(case)
        metadata = answer.get("selector_metadata") if isinstance(answer, Mapping) else None
        count = metadata.get("withheld_recipients") if isinstance(metadata, Mapping) else None
        if _arguments(case).get("target") in FANOUT_KINDS and not _refused(case) and count:
            withheld.append(str(case["name"]))
    assert withheld or "send_message fanout withheld" in _exempt_names(), (
        "no fanout send records a withheld recipient, and no row names it"
    )


def test_every_recipient_admission_pair_recorded_or_named() -> None:
    sends = _calls(_cases(), SEND, ATTACH)
    exempt = _exempt_names()
    wrong: list[str] = []
    for (sender, recipient), admitted in _admission_pairs().items():
        tagged = [case for case in sends if (sender, recipient) in _admission_tags(case)]
        if not tagged:
            if f"recipient_admission {sender} {recipient}" not in exempt:
                wrong.append(f"{sender} -> {recipient}: no case")
            continue
        for case in tagged:
            refused = _error_code(case) == RECIPIENT_REFUSED and not _added(case, MESSAGES_TABLE)
            if admitted and not _delivered(case):
                wrong.append(f"{case['name']}: {sender} -> {recipient} is not delivered")
            if not admitted and not refused:
                wrong.append(f"{case['name']}: {sender} -> {recipient} is not refused")
    assert not wrong, f"recipient admission pairs not recorded as the definitions decide: {wrong}"


def test_recipient_admission_tags_name_known_definitions() -> None:
    cases = _cases()
    names = {str(entry["name"]) for entry in _definitions()}
    unknown = sorted(
        f"{case['name']}: {sender} -> {recipient}"
        for case in cases
        for sender, recipient in _admission_tags(case)
        if sender not in names | {OPERATOR} or recipient not in names | {UNRESOLVED}
    )
    assert not unknown, f"admission tags naming no synthetic definition: {unknown}"


def _seeded_principals(case: Mapping[str, Any]) -> dict[str, Mapping[str, Any]]:
    principals: dict[str, Mapping[str, Any]] = {}
    for step in case.get("seed") or []:
        principal = step.get("principal") if isinstance(step, Mapping) else None
        if isinstance(principal, Mapping):
            principals[str(principal.get("label"))] = principal
    return principals


def _admission_mismatches(
    case: Mapping[str, Any], definitions: set[str], declared: set[str]
) -> list[str]:
    """Where an admission tag disagrees with the case's caller or its one recipient.

    The caller is the principal the credential names; the recipient is the principal the
    ``target_id`` placeholder names. The operator sender is an unspawned session of the
    ``default`` definition; an unresolved recipient's definition is in neither the definitions
    file nor the startup.
    """
    principals = _seeded_principals(case)
    caller = principals.get(str(case.get("credential", "")).partition(":")[2])
    match = SESSION_PLACEHOLDER.fullmatch(str(_arguments(case).get("target_id", "")))
    recipient = principals.get(match.group(1)) if match else None
    name = str(case["name"])
    wrong: list[str] = []
    for sender, target in _admission_tags(case):
        if caller is None:
            wrong.append(f"{name}: the credential names no seeded principal")
        elif sender == OPERATOR:
            if caller.get("kind") != "session" or caller.get("agent") != OPERATOR_AGENT:
                wrong.append(f"{name}: the caller is not an unspawned {OPERATOR_AGENT} session")
        elif caller.get("agent") != sender:
            wrong.append(f"{name}: the caller's definition is not {sender}")
        if recipient is None:
            wrong.append(f"{name}: target_id names no seeded principal")
        elif target == UNRESOLVED:
            if recipient.get("agent") in definitions | declared:
                wrong.append(f"{name}: the recipient's definition resolves")
        elif recipient.get("agent") != target:
            wrong.append(f"{name}: the recipient's definition is not {target}")
    return wrong


def test_recipient_admission_tags_match_seeded_principals() -> None:
    cases = _cases()
    definitions = {str(entry["name"]) for entry in _definitions()}
    declared = set(pilot_family.definition_names(pilot_family.startup(FAMILY), "agents"))
    tagged = [case for case in cases if _admission_tags(case)]
    assert tagged, "no agents_mcp case carries a recipient admission tag"
    wrong = [item for case in tagged for item in _admission_mismatches(case, definitions, declared)]
    assert not wrong, f"admission tags that disagree with the seeded principals: {wrong}"
    control = copy.deepcopy(tagged[0])
    sender, target = _admission_tags(control)[0]
    control["tags"] = [f"{SCOPE_PREFIX}:{ADMISSION_TAG}:{target}:{sender}"]
    assert _admission_mismatches(control, definitions, declared), (
        "the principal check misses a tag whose sender and recipient are swapped"
    )


def test_attachment_stored_once_per_message_or_named() -> None:
    attached = [case for case in _calls(_cases(), ATTACH) if _delivered(case)]
    assert attached or "send_attachment stored" in _exempt_names(), (
        "no stored attachment is recorded, and no row names it"
    )
    wrong = [
        str(case["name"])
        for case in attached
        if _added(case, ATTACHMENTS_TABLE) != _added(case, MESSAGES_TABLE)
    ]
    assert not wrong, f"stored attachments not one per message row: {wrong}"


def test_message_reads_change_nothing() -> None:
    reads = _calls(_cases(), *READS)
    assert reads, "no message or attachment read is recorded"
    wrong: list[str] = []
    for case in reads:
        if not _compared(case, MESSAGES_TABLE):
            wrong.append(f"{case['name']}: no {MESSAGES_TABLE} delta is compared")
        if pilot_family.has_recorded_delta(case):
            wrong.append(f"{case['name']}: records a row change")
    assert not wrong, f"message reads with a side effect: {wrong}"


def test_inbox_direction_alias_answered_or_named() -> None:
    answered = [
        case
        for case in _calls(_cases(), READS[2])
        if _arguments(case).get("direction") == INBOX_ALIAS and not _refused(case)
    ]
    assert answered or f"get_inter_session_messages direction {INBOX_ALIAS}" in _exempt_names(), (
        f"no message list answers the {INBOX_ALIAS} direction, and no row names it"
    )


def test_wait_registrations_answer_waiting_and_store_the_wait() -> None:
    registered = [case for case in _calls(_cases(), WAIT) if not _refused(case)]
    assert registered, "no coordination wait registration is recorded"
    wrong: list[str] = []
    for case in registered:
        answer = _answer(case)
        if not isinstance(answer, Mapping) or answer.get("outcome") != WAITING:
            wrong.append(f"{case['name']}: the answer is not a {WAITING} wait")
        elif not _added(case, WAITS_TABLE):
            wrong.append(f"{case['name']}: no {WAITS_TABLE} row is recorded")
    assert not wrong, f"wait registrations that did not register a waiting wait: {wrong}"


def test_direct_admit_team_from_a_seeded_seat_is_refused_and_writes_nothing() -> None:
    calls = [
        case
        for case in _calls(_cases(), ADMIT)
        if _error_code(case) == TEAM_CALLER_INVALID and _team_seeded(case)
    ]
    assert calls, "no seat of a seeded team is refused a direct admit_team call"
    wrong: list[str] = []
    for case in calls:
        if not case.get("db_delta"):
            wrong.append(f"{case['name']}: no delta is compared")
        if pilot_family.has_recorded_delta(case):
            wrong.append(f"{case['name']}: records a row change")
    assert not wrong, f"refused admit_team calls that wrote: {wrong}"


def _live_seat_map(case: Mapping[str, Any]) -> Mapping[str, Any]:
    answer = _answer(case)
    live = answer.get("live") if isinstance(answer, Mapping) else None
    return live if isinstance(live, Mapping) else {}


def _team_seats(case: Mapping[str, Any]) -> set[str]:
    """The seat names the case's ``team`` seed steps declare."""
    seats: set[str] = set()
    for step in case.get("seed") or []:
        team = step.get("team") if isinstance(step, Mapping) else None
        declared = team.get("seats") if isinstance(team, Mapping) else None
        if isinstance(declared, Mapping):
            seats.update(str(name) for name in declared)
    return seats


def _maps_only_seeded_seats(case: Mapping[str, Any]) -> bool:
    """Whether the answer's live map is non-empty and names only seats of the seeded team."""
    live = _live_seat_map(case)
    return bool(live) and set(map(str, live)) <= _team_seats(case)


def test_team_scoped_seat_check_answered_or_named() -> None:
    checks = [
        case
        for case in _calls(_cases(), SEATS)
        if _team_seeded(case)
        and _arguments(case).get("team_id")
        and not _refused(case)
        and _maps_only_seeded_seats(case)
    ]
    assert checks or "check_runbook_seats team" in _exempt_names(), (
        "no seat check maps a live seat of a seeded team, and no row names it"
    )


def test_seat_map_naming_a_seat_outside_the_seeded_team_is_not_counted() -> None:
    team: dict[str, Any] = {"seats": {"synthetic-seat": {"agent": "synthetic-team-seat"}}}
    seeded: dict[str, Any] = {
        "seed": [{"team": team}],
        "response": {"success": True, "result": {"live": {"synthetic-seat": "@uuid:1@"}}},
    }
    stray = copy.deepcopy(seeded)
    stray["response"]["result"]["live"] = {"synthetic-other-seat": "@uuid:1@"}
    empty = copy.deepcopy(seeded)
    empty["response"]["result"]["live"] = {}
    assert _maps_only_seeded_seats(seeded), "a live seat of the seeded team is not counted"
    assert not _maps_only_seeded_seats(stray), "a live seat outside the seeded team is counted"
    assert not _maps_only_seeded_seats(empty), "an empty live map is counted"


def test_agents_mcp_replay_target_in_the_time_gate() -> None:
    _cases()
    targets = tuple(getattr(pilot_time_gate, TIME_TARGETS, ()))
    assert FAMILY in targets, "the agents_mcp replay target is not in the time gate"
    assert FAMILY not in pilot_time_gate.TARGETS, "the agents_mcp target is in the pilot sum"


def test_agents_mcp_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the agents_mcp pin module is absent"
    assert sorted(pinned) == sorted(files), "the agents_mcp pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "agents_mcp is not in the full pin"


def test_agents_mcp_cases_pass_pilot_lint_and_send_policy() -> None:
    cases = _cases()
    policy = _effective()
    tools = {
        (str(item["server"]), str(item["tool"]))
        for entries in policy.get("tools", {}).values()
        for item in entries
    }
    problems: dict[str, list[str]] = {}
    for case in cases:
        found = pilot_scan.lint_pilot_case(case, policy=policy)
        steps = [
            s["http"] for s in case.get("seed", []) or [] if isinstance(s, Mapping) and "http" in s
        ]
        for step in steps:
            if not _route_known(policy, str(step.get("method")), str(step.get("path"))):
                found.append(f"{step.get('method')} {step.get('path')} is not inventoried")
        for tool in (_called(case), _schema_target(case)):
            if tool is not None and tool not in tools:
                found.append(f"{tool[0]}:{tool[1]} is not inventoried")
        if found:
            problems[str(case["name"])] = found
    assert not problems, f"agents_mcp cases the pilot lint or send policy refuses: {problems}"


def test_agents_mcp_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"agents_mcp files name bundled definitions: {findings}"


def test_agents_mcp_global_state_cases_scoped_or_isolated() -> None:
    problems = pilot_scan.check_global_state(FAMILY, cases=_cases())
    assert not problems, f"agents_mcp cases touching global state: {problems}"


def test_sentinel_agents_mcp_family_holds_no_server_minted_value() -> None:
    hits = pilot_scan.scan_dirs(pilot_family.family_files(_cases(), (FAMILY,)))
    assert not hits, f"agents_mcp files hold refused shapes: {hits}"
