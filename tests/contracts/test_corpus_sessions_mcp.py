"""The sessions MCP corpus: input schemas and their hashes, tool calls, faults, debt and the
refusals of the ``set_handoff`` gates.

Every test reads the committed corpus. Each one first requires the family's cases to exist, so
none passes on an absent corpus, and each required set is built from the tool inventory of
``family_policy/sessions_mcp.json`` or from a table in this file, never from the recorded cases,
so a test cannot pass on an empty subset. An item the daemon cannot reach is satisfied only by a
``cannot_record`` row of the family file that names it, in ``item`` or in ``rows``:

- one half of a tool row as ``success MCP <server>:<tool>`` or ``refusal MCP <server>:<tool>``;
  the other half is still required;
- a debt entry as its waiver id (hyphenated);
- the injected fault of a tool row as ``fault MCP <server>:<tool>``;
- a ``set_handoff`` gate as ``set_handoff <error_code>``, its staged success as
  ``set_handoff staged`` and a refused selector value as ``set_handoff clear_session <value>``.

A free-text row that names none of these satisfies nothing. Synthetic definitions only: the one
bundled name the startup may declare is ``default``.
"""

from __future__ import annotations

import hashlib
import json
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.workflows.agent_models import AgentDefinitionBody
from tests.contracts import pilot_family, pilot_policy, pilot_scan, pilot_time_gate

FAMILY = "sessions_mcp"
FAMILY_FILE = pilot_family.CONTRACTS_DIR / "family_policy" / f"{FAMILY}.json"
# One sha256 per tool of the inventory over its recorded schema; see schema_hash.
HASH_FILE = pilot_family.CONTRACTS_DIR / f"{FAMILY}_schema_hashes.json"
PIN = (FAMILY, "SESSIONS_MCP")
# The second time-gate tuple, holding this corpus's own replay targets.
TIME_TARGETS = "SESSIONS_AGENTS_TARGETS"
FAULT_PREFIX = f"{FAMILY}_fault_"
SCHEMA_FIELDS = ("name", "description", "inputSchema")
HANDOFF = ("gobby-sessions", "set_handoff")
HANDOFF_TABLE = "session_handoffs"
# The terminal tools: this family records their schemas only; the terminal corpus owns their
# calls and their inventory rows (tests/contracts/family_policy/terminal_gap.json).
SCHEMA_ONLY = frozenset(
    {
        ("gobby-sessions", "send_keys"),
        ("gobby-sessions", "send_wake"),
        ("gobby-sessions", "capture_output"),
        ("gobby-sessions", "terminate_terminal"),
    }
)
# Every refusal the ``set_handoff`` tool itself answers, by error code, in the order the tool
# reaches them; those from terminal_target_not_live on follow the live pane check. The reconcile
# of an expired caller answers compact_identity_conflict, or compact_identity_reconciliation_failed
# by default. A staged call ends the tool's answer; the codes of the compact command's later
# delivery into the pane (composer_not_clean, interrupt_unconfirmed and the like) are answered by
# that delivery, not by this tool, so they are not listed here.
HANDOFF_GATES = (
    "compact_unconfirmed",
    "session_context_required",
    "session_not_found",
    "invalid_handoff",
    "web_chat_registry_unavailable",
    "dispatch_failed",
    "unsupported_session_type",
    "session_deleted",
    "no_compaction_command",
    "headless_agent_run",
    "terminal_target_unavailable",
    "terminal_target_not_live",
    "compact_identity_conflict",
    "compact_identity_reconciliation_failed",
    "interrupt_observation_unavailable",
    "staging_failed",
)
# The removed selector: each value is refused before the tool runs.
CLEAR_SELECTOR = "clear_session"
CLEAR_VALUES = (True, False)
# Each sessions MCP debt entry (its waiver id, hyphenated) on the tool its case calls.
DEBT_TOOLS: dict[str, tuple[str, str]] = {
    "sessions.mcp-get-session-commits.unified-time-bounds": (
        "gobby-sessions",
        "get_session_commits",
    ),
    "sessions.mcp-get-session-commits.remote-owner-served": (
        "gobby-sessions",
        "get_session_commits",
    ),
    "sessions.mcp-get-session-messages.remote-owner-served": (
        "gobby-sessions",
        "get_session_messages",
    ),
    "sessions.mcp-mark-loop-complete.internal-error-redaction": (
        "gobby-sessions",
        "mark_loop_complete",
    ),
    "sessions.mcp-get-session-messages.internal-error-redaction": (
        "gobby-sessions",
        "get_session_messages",
    ),
    "sessions.mcp-search-session-messages.internal-error-redaction": (
        "gobby-sessions",
        "search_session_messages",
    ),
    "sessions.mcp-register-session.internal-error-redaction": (
        "gobby-sessions",
        "register_session",
    ),
}
# The debt entries whose case calls a tool on a session another machine owns.
OWNERSHIP_ENTRIES = (
    "sessions.mcp-get-session-commits.remote-owner-served",
    "sessions.mcp-get-session-messages.remote-owner-served",
)
OWNER_TEXT = "belongs to remote machine"


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, "the sessions_mcp corpus has no recorded case"
    return cases


def _family_file() -> dict[str, Any]:
    document: dict[str, Any] = json.loads(FAMILY_FILE.read_text())
    return document


def _effective() -> Mapping[str, Any]:
    policy = pilot_policy.load_policy()
    return pilot_policy.effective_policy(policy, pilot_policy.load_family_policies(policy=policy))


def _behaviour_tools() -> list[tuple[str, str]]:
    tools = [
        (str(entry["server"]), str(entry["tool"]))
        for entries in _family_file().get("tools", {}).values()
        for entry in entries
    ]
    assert tools, "the sessions_mcp family file lists no tool"
    inventoried = SCHEMA_ONLY.intersection(tools)
    assert not inventoried, f"the terminal family inventories {sorted(inventoried)}, not this one"
    return tools


def _tools() -> list[tuple[str, str]]:
    """Every tool whose schema this family records: its own tools and the terminal tools."""
    return [*_behaviour_tools(), *sorted(SCHEMA_ONLY)]


def _row(tool: tuple[str, str]) -> str:
    return f"MCP {tool[0]}:{tool[1]}"


def _exempt_names() -> set[str]:
    """Every entry a cannot-record row of the family file names, in its item or its rows."""
    named: set[str] = set()
    for row in _family_file().get("cannot_record", []):
        named.add(str(row.get("item")))
        named.update(str(item) for item in row.get("rows", []) or [])
    return named


def _arguments(case: Mapping[str, Any]) -> Mapping[str, Any]:
    invocation = case.get("invocation")
    arguments = invocation.get("arguments") if isinstance(invocation, Mapping) else None
    return arguments if isinstance(arguments, Mapping) else {}


def _schema_target(case: Mapping[str, Any]) -> tuple[str, str] | None:
    """The (server, tool) a ``get_tool_schema`` discovery case asks for."""
    if not pilot_family.is_discovery_case(case):
        return None
    if case["invocation"].get("tool") != "get_tool_schema":
        return None
    arguments = _arguments(case)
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
        arguments = _arguments(case)
        return str(arguments.get("server_name")), str(arguments.get("tool_name"))
    return server, tool


def _tool_arguments(case: Mapping[str, Any]) -> Mapping[str, Any]:
    """The arguments the called tool receives: the proxy's inner ``arguments`` (or its ``args``
    alias) for a ``call_tool`` case, else the invocation's own arguments."""
    arguments = _arguments(case)
    invocation = case.get("invocation")
    if not isinstance(invocation, Mapping) or (
        str(invocation.get("server")),
        str(invocation.get("tool")),
    ) != ("gobby", "call_tool"):
        return arguments
    inner = arguments.get("arguments", arguments.get("args"))
    return inner if isinstance(inner, Mapping) else {}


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


def _calls(cases: list[dict[str, Any]], tool: tuple[str, str]) -> list[dict[str, Any]]:
    return [
        case
        for case in cases
        if case.get("target", "front_door") != "backend" and _called(case) == tool
    ]


def _tagged(cases: list[dict[str, Any]], entry: str) -> list[dict[str, Any]]:
    return [case for case in cases if f"debt:{entry}" in (case.get("tags") or [])]


def _error_code(case: Mapping[str, Any]) -> str | None:
    answer = _answer(case)
    code = answer.get("error_code") if isinstance(answer, Mapping) else None
    return code if isinstance(code, str) else None


def _staged(case: Mapping[str, Any]) -> bool:
    answer = _answer(case)
    return isinstance(answer, Mapping) and answer.get("handoff_staged") is True


def _refused(case: Mapping[str, Any]) -> bool:
    """Whether a case shows a refusal: an error envelope, an error code or a failed answer."""
    return not pilot_family.succeeded(case) or _error_code(case) is not None


def _route_known(policy: Mapping[str, Any], method: str, path: str) -> bool:
    return any(
        pair.get("method") in (method, "*") and pilot_policy.route_matches(pair["route"], path)
        for pairs in policy.get("routes", {}).values()
        for pair in pairs
    )


def test_sessions_mcp_family_in_manifest() -> None:
    cases = _cases()
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        "the manifest does not declare the sessions_mcp family as a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "the sessions_mcp family is not shared"
    assert "definitions" in pilot_family.startup(FAMILY), (
        "the sessions_mcp startup declares nothing"
    )
    wrong = [c["name"] for c in cases if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"sessions_mcp cases outside the family prefix: {wrong}"


def test_sessions_mcp_definitions_synthetic_and_inventory_holds(tmp_path: Path) -> None:
    _cases()
    entry = pilot_family.startup(FAMILY)
    agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
    assert "default" in agents, f"the sessions_mcp startup declares agents {sorted(agents)}"
    foreign = [name for name in agents if name != "default" and not name.startswith("synthetic-")]
    assert not foreign, f"sessions_mcp startup agents that are not synthetic: {foreign}"
    for agent in agents.values():
        AgentDefinitionBody.model_validate(agent["definition"])
    for kind in ("rules", "pipelines"):
        names = pilot_family.definition_names(entry, kind)
        wrong = sorted(name for name in names if not name.startswith("synthetic-"))
        assert not wrong, f"sessions_mcp startup {kind} that are not synthetic: {wrong}"
    check = pilot_family.check_inventory(entry, tmp_path)
    assert check.undeclared == (), (
        f"undeclared rows after the sessions_mcp startup: {check.undeclared}"
    )
    assert check.control_flagged, "the inventory check misses an undeclared row"


def test_every_sessions_tool_schema_recorded() -> None:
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
    assert not missing, f"sessions tools without their recorded input schema: {missing}"


def test_schema_cases_precede_every_tool_call() -> None:
    cases = _cases()
    first_call = next((i for i, case in enumerate(cases) if _called(case) is not None), None)
    assert first_call is not None, "no sessions_mcp case calls a tool"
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


def test_schema_hashes_cover_every_tool() -> None:
    _cases()
    tools = [tool for tool, _ in _hash_entries()]
    assert tools == sorted(set(tools)), f"{HASH_FILE.name} entries are unsorted or repeated"
    expected = {f"{server}:{tool}" for server, tool in _tools()}
    assert set(tools) == expected, (
        f"schema hashes missing {sorted(expected - set(tools))}, "
        f"extra {sorted(set(tools) - expected)}"
    )


def test_schema_hashes_match_the_recorded_schemas() -> None:
    schemas = _schema_cases(_cases())
    hashes = dict(_hash_entries())
    wrong: list[str] = []
    for tool in _tools():
        case = schemas.get(tool)
        recorded = _schema_tool(case) if case is not None else None
        if recorded is None:
            wrong.append(f"{tool[0]}:{tool[1]}: no recorded schema to hash")
        elif hashes.get(f"{tool[0]}:{tool[1]}") != schema_hash(recorded):
            wrong.append(f"{tool[0]}:{tool[1]}: the hash differs from its recorded schema")
    assert not wrong, f"schema hashes that do not match the recordings: {wrong}"


def test_every_sessions_tool_has_success_and_refusal() -> None:
    cases = _cases()
    exempt = _exempt_names()
    missing: list[str] = []
    for tool in _behaviour_tools():
        if tool == HANDOFF:
            continue
        needed = {
            outcome
            for outcome, half in ((True, "success"), (False, "refusal"))
            if f"{half} {_row(tool)}" not in exempt
        }
        outcomes = {pilot_family.succeeded(case) for case in _calls(cases, tool)}
        if not needed <= outcomes:
            missing.append(_row(tool))
    assert not missing, f"sessions tools without a success and a refusal case: {missing}"


def test_schema_only_tools_have_no_call_case() -> None:
    cases = _cases()
    called = sorted(
        f"{case['name']}: {_row(tool)}"
        for case in cases
        if (tool := _called(case)) is not None and tool in SCHEMA_ONLY
    )
    assert not called, f"sessions_mcp cases calling a schema-only terminal tool: {called}"


def test_every_sessions_tool_fault_recorded_or_named() -> None:
    cases = _cases()
    exempt = _exempt_names()
    missing: list[str] = []
    for tool in _behaviour_tools():
        faults = [
            case for case in _calls(cases, tool) if str(case["name"]).startswith(FAULT_PREFIX)
        ]
        if faults or f"fault {_row(tool)}" in exempt:
            continue
        missing.append(_row(tool))
    assert not missing, f"sessions tools without an injected fault case or its row: {missing}"


def test_fault_cases_are_refusals() -> None:
    faults = [case for case in _cases() if str(case["name"]).startswith(FAULT_PREFIX)]
    exempt = _exempt_names()
    named = [tool for tool in _behaviour_tools() if f"fault {_row(tool)}" in exempt]
    assert faults or named, "no sessions_mcp fault is recorded or named"
    served = [str(case["name"]) for case in faults if not _refused(case)]
    assert not served, f"sessions_mcp fault cases answered as a success: {served}"


def test_every_sessions_mcp_debt_entry_recorded_on_its_tool() -> None:
    cases = _cases()
    exempt = _exempt_names()
    missing: list[str] = []
    for entry, tool in DEBT_TOOLS.items():
        tagged = _tagged(cases, entry)
        if not tagged and entry not in exempt:
            missing.append(f"{entry}: no case")
        missing.extend(
            f"{entry}: {case['name']} calls another tool"
            for case in tagged
            if _called(case) != tool
        )
    assert not missing, f"sessions MCP debt entries without their recorded case: {missing}"


def test_sessions_mcp_debt_tags_name_known_entries() -> None:
    unknown = sorted(
        f"{case['name']}: {tag}"
        for case in _cases()
        for tag in case.get("tags") or []
        if str(tag).startswith("debt:") and str(tag).removeprefix("debt:") not in DEBT_TOOLS
    )
    assert not unknown, f"sessions_mcp cases tagged with an unknown debt entry: {unknown}"


def test_remote_owner_tool_cases_refused_naming_the_owner() -> None:
    cases = _cases()
    exempt = _exempt_names()
    wrong: list[str] = []
    for entry in OWNERSHIP_ENTRIES:
        tagged = _tagged(cases, entry)
        if not tagged and entry not in exempt:
            wrong.append(f"{entry}: no case")
        for case in tagged:
            if not _refused(case):
                wrong.append(f"{case['name']}: served")
            elif OWNER_TEXT not in json.dumps(_answer(case)):
                wrong.append(f"{case['name']}: the refusal does not name the owning machine")
    assert not wrong, f"remote-owner tool cases served or refused without the owner: {wrong}"


def test_every_set_handoff_gate_refusal_recorded_or_named() -> None:
    calls = _calls(_cases(), HANDOFF)
    exempt = _exempt_names()
    recorded = {_error_code(case) for case in calls if _refused(case)}
    missing = [
        gate
        for gate in HANDOFF_GATES
        if gate not in recorded and f"set_handoff {gate}" not in exempt
    ]
    assert not missing, f"set_handoff gate refusals neither recorded nor named: {missing}"


def test_set_handoff_gate_refusals_stage_nothing() -> None:
    calls = [case for case in _calls(_cases(), HANDOFF) if _error_code(case) in HANDOFF_GATES]
    assert calls, "no set_handoff gate refusal is recorded"
    wrong: list[str] = []
    for case in calls:
        compared = [
            entry
            for entry in case.get("db_delta", []) or []
            if isinstance(entry, Mapping) and entry.get("table") == HANDOFF_TABLE
        ]
        if not compared:
            wrong.append(f"{case['name']}: no {HANDOFF_TABLE} delta is compared")
        if _staged(case):
            wrong.append(f"{case['name']}: the refusal reports a staged handoff")
        added = [t for t, _ in pilot_family.recorded_rows(case, "added") if t == HANDOFF_TABLE]
        if added:
            wrong.append(f"{case['name']}: adds {len(added)} {HANDOFF_TABLE} rows")
    assert not wrong, f"set_handoff gate refusals that stage a handoff: {wrong}"


def test_set_handoff_refuses_each_clear_session_value() -> None:
    calls = _calls(_cases(), HANDOFF)
    exempt = _exempt_names()
    missing: list[str] = []
    for value in CLEAR_VALUES:
        sent = [case for case in calls if _tool_arguments(case).get(CLEAR_SELECTOR) is value]
        if not sent:
            if f"set_handoff {CLEAR_SELECTOR} {json.dumps(value)}" not in exempt:
                missing.append(f"{CLEAR_SELECTOR}={json.dumps(value)}: no case")
            continue
        missing.extend(
            f"{case['name']}: {CLEAR_SELECTOR}={json.dumps(value)} is accepted"
            for case in sent
            if not _refused(case) or _staged(case)
        )
    assert not missing, f"set_handoff selector values not recorded as refused: {missing}"


def test_proxied_set_handoff_arguments_are_read_from_the_inner_call() -> None:
    proxy: dict[str, Any] = {"server": "gobby", "tool": "call_tool"}
    direct: dict[str, Any] = {
        "invocation": {
            "server": HANDOFF[0],
            "tool": HANDOFF[1],
            "arguments": {CLEAR_SELECTOR: True},
        }
    }
    inner = {"server_name": HANDOFF[0], "tool_name": HANDOFF[1]}
    proxied: dict[str, Any] = {
        "invocation": {**proxy, "arguments": {**inner, "arguments": {CLEAR_SELECTOR: False}}}
    }
    aliased: dict[str, Any] = {
        "invocation": {**proxy, "arguments": {**inner, "args": {CLEAR_SELECTOR: True}}}
    }
    bare: dict[str, Any] = {"invocation": {**proxy, "arguments": {CLEAR_SELECTOR: True}}}
    assert _tool_arguments(direct).get(CLEAR_SELECTOR) is True, "direct arguments are not read"
    assert _tool_arguments(proxied).get(CLEAR_SELECTOR) is False, "inner arguments are not read"
    assert _tool_arguments(aliased).get(CLEAR_SELECTOR) is True, "the args alias is not read"
    assert CLEAR_SELECTOR not in _tool_arguments(bare), "the proxy's own arguments are read"


def test_set_handoff_staged_success_recorded_or_named() -> None:
    calls = _calls(_cases(), HANDOFF)
    staged = [case for case in calls if _staged(case)]
    assert staged or "set_handoff staged" in _exempt_names(), (
        "the staged set_handoff answer is neither recorded nor named"
    )


def test_sessions_mcp_replay_target_in_the_time_gate() -> None:
    _cases()
    targets = tuple(getattr(pilot_time_gate, TIME_TARGETS, ()))
    assert FAMILY in targets, "the sessions_mcp replay target is not in the time gate"
    assert FAMILY not in pilot_time_gate.TARGETS, "the sessions_mcp target is in the pilot sum"


def test_sessions_mcp_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the sessions_mcp pin module is absent"
    assert sorted(pinned) == sorted(files), "the sessions_mcp pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "sessions_mcp is not in the full pin"


def test_sessions_mcp_cases_pass_pilot_lint_and_send_policy() -> None:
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
    assert not problems, f"sessions_mcp cases the pilot lint or send policy refuses: {problems}"


def test_sessions_mcp_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"sessions_mcp files name bundled definitions: {findings}"


def test_sessions_mcp_global_state_cases_scoped_or_isolated() -> None:
    problems = pilot_scan.check_global_state(FAMILY, cases=_cases())
    assert not problems, f"sessions_mcp cases touching global state: {problems}"


def test_sentinel_sessions_mcp_family_holds_no_server_minted_value() -> None:
    hits = pilot_scan.scan_dirs(pilot_family.family_files(_cases(), (FAMILY,)))
    assert not hits, f"sessions_mcp files hold refused shapes: {hits}"
