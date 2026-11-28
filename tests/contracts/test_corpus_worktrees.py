"""The worktrees corpus: the worktree and clone tools and the source-control HTTP rows, on
temporary git repositories.

Every test reads the committed corpus. Each one first requires the family's cases to exist, so
none passes on an absent corpus, and each required set is built from the tool and route blocks
of ``family_policy/worktrees.json`` or from a table in this file, never from the recorded cases,
so a test cannot pass on an empty subset. The tests split by block so a recording slice can name
the ones it leaves failing: schemas and their hashes, the worktree tools, the clone tools, the
HTTP rows and the admission cells.

Git state is observed in the forms a v3 case carries: a ``git`` seed that builds a history the
startup declares with its expected SHAs, the answer's fields and the compared ``worktrees``,
``worktree_notes`` and ``clones`` row deltas. Every case runs in its own temporary checkout,
except a clone created from the daemon's own checkout, which runs on its own daemon.

An item the daemon cannot reach is satisfied only by a ``cannot_record`` row of the family file
that names it, in ``item`` or in ``rows``:

- a tool row as its ledger key, ``MCP <server>:<tool>``, or one half of it as
  ``success MCP <server>:<tool>`` or ``refusal MCP <server>:<tool>``;
- an HTTP row as ``<METHOD> <route>``, or one half of it as ``success <METHOD> <route>`` or
  ``refusal <METHOD> <route>``;
- a tool refusal of the table below as ``<tool> <item>``; the note writer's refusal of a caller
  whose definition lacks the note capability is never exempt;
- a route refusal of the table below as ``<METHOD> <route> <status>``;
- an admission cell as its case name.

A free-text row that names none of these satisfies nothing. Synthetic definitions only: the one
bundled name the startup may declare is ``default``. No case spawns, signals or composes into a
terminal, and no case reaches another machine; those vectors are in-process.
"""

from __future__ import annotations

import hashlib
import json
import re
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from gobby.utils.session_context import SESSION_SELECTOR_HEADERS
from gobby.workflows.agent_models import AgentDefinitionBody
from tests.contracts import pilot_family, pilot_policy, pilot_scan, pilot_time_gate
from tests.contracts.admission_matrix import Cell, build_cells, policy_rows

FAMILY = "worktrees"
FAMILY_FILE = pilot_family.CONTRACTS_DIR / "family_policy" / f"{FAMILY}.json"
# One sha256 per tool of the inventory over its recorded schema; see schema_hash.
HASH_FILE = pilot_family.CONTRACTS_DIR / f"{FAMILY}_schema_hashes.json"
PIN = (FAMILY, "WORKTREES")
# The second time-gate tuple, holding this corpus's own replay targets.
TIME_TARGETS = "SESSIONS_AGENTS_TARGETS"
ROUTE_PREFIX = "/api/source-control"
ADMISSION = f"{FAMILY}_admission_"
WORKTREE_BLOCK = "worktrees"
CLONE_BLOCK = "clones"
WORKTREE_SERVER = "gobby-worktrees"
CLONE_SERVER = "gobby-clones"
SCHEMA_FIELDS = ("name", "description", "inputSchema")
SUCCESS = "success"
REFUSAL = "refusal"
READ_METHODS = frozenset({"GET"})
WORKTREES_TABLE = "worktrees"
NOTES_TABLE = "worktree_notes"
CLONES_TABLE = "clones"
NOTE = (WORKTREE_SERVER, "set_worktree_note")
MERGE = (WORKTREE_SERVER, "merge_worktree")
# The tools whose answers read and change nothing.
READ_TOOLS = frozenset(
    {
        (WORKTREE_SERVER, "get_worktree"),
        (WORKTREE_SERVER, "list_worktrees"),
        (WORKTREE_SERVER, "get_worktree_stats"),
        (WORKTREE_SERVER, "get_worktree_by_task"),
        (WORKTREE_SERVER, "detect_stale_worktrees"),
        (CLONE_SERVER, "get_clone"),
        (CLONE_SERVER, "list_clones"),
        (CLONE_SERVER, "get_clone_by_task"),
        (CLONE_SERVER, "get_clone_stats"),
        (CLONE_SERVER, "detect_stale_clones"),
    }
)
# The tools and rows whose success runs git in the case checkout.
GIT_TOOLS = frozenset(
    {
        (WORKTREE_SERVER, "create_worktree"),
        (WORKTREE_SERVER, "delete_worktree"),
        (WORKTREE_SERVER, "sync_worktree"),
        (WORKTREE_SERVER, "merge_worktree"),
        (WORKTREE_SERVER, "push_branch"),
        (WORKTREE_SERVER, "mark_worktree_merged"),
        (CLONE_SERVER, "create_clone"),
        (CLONE_SERVER, "delete_clone"),
        (CLONE_SERVER, "sync_clone"),
        (CLONE_SERVER, "merge_clone"),
    }
)
# The clone tools bind to the daemon's own project and checkout, which the harness builds, so a
# clone created from that checkout builds no history a case seed declares. Such a success runs
# on its own daemon, so the row it creates in the daemon's project reaches no other case.
DAEMON_CHECKOUT_TOOLS = frozenset({(CLONE_SERVER, "create_clone")})
GIT_ROWS = frozenset(
    {
        ("POST", "/api/source-control/worktrees"),
        ("DELETE", "/api/source-control/worktrees/{worktree_id}"),
        ("POST", "/api/source-control/worktrees/{worktree_id}/sync"),
        ("DELETE", "/api/source-control/clones/{clone_id}"),
        ("POST", "/api/source-control/clones/{clone_id}/sync"),
    }
)
# The tools whose success adds exactly one row to their table.
CREATE_TOOLS = frozenset({(WORKTREE_SERVER, "create_worktree"), (CLONE_SERVER, "create_clone")})
# A refusal item matches a case by its answer's error code, or by a fragment of its error text
# where the tool answers with no code.
CODE, TEXT = "code", "text"
REFUSALS: dict[tuple[str, str], dict[str, tuple[str, str]]] = {
    (WORKTREE_SERVER, "create_worktree"): {
        "branch_conflict": (CODE, "branch_conflict"),
        "branch_not_found": (CODE, "branch_not_found"),
        "merge_target_is_source_branch": (CODE, "merge_target_is_source_branch"),
    },
    (WORKTREE_SERVER, "delete_worktree"): {
        "worktree_removal_in_progress": (CODE, "worktree_removal_in_progress"),
    },
    NOTE: {"note_capability": (TEXT, "Caller's definition must grant")},
}
NEVER_EXEMPT = frozenset({(NOTE, "note_capability")})
# The fields a merge answer carries about a required cutover; a refusal carries none of them.
ADVISORY_FIELDS = ("cutover_required", "cutover_command", "changed_schema_identity_path")
# The route refusals, each a status and a text its body carries, by row.
ROW_REFUSALS: dict[tuple[str, str], dict[str, str]] = {
    ("GET", "/api/source-control/worktrees"): {"403": "machine_not_found"},
    ("POST", "/api/source-control/worktrees"): {
        "409": "branch_conflict",
        "404": "Project not found",
    },
    ("DELETE", "/api/source-control/worktrees/{worktree_id}"): {"404": "Worktree not found"},
    ("POST", "/api/source-control/worktrees/{worktree_id}/sync"): {"404": "Worktree not found"},
    ("GET", "/api/source-control/clones"): {"403": "machine_not_found"},
    ("DELETE", "/api/source-control/clones/{clone_id}"): {"404": "Clone not found"},
    ("POST", "/api/source-control/clones/{clone_id}/sync"): {"404": "Clone not found"},
}
RUN_TABLE = "agent_runs"
TERMINAL_TABLE = "terminals"
# Every table whose name starts with this prefix belongs to terminal composition.
TERMINAL_TABLE_PREFIX = "terminal"
REACH_TABLES = (RUN_TABLE, TERMINAL_TABLE)
# Each caller class and the credential kinds (the part before ``:``) a cell of it may send.
CALLER_CREDENTIALS: dict[str, frozenset[str]] = {
    "none": frozenset({"none"}),
    "api_key": frozenset({"api_key"}),
    "local_operator": frozenset({"operator"}),
    "cookie": frozenset({"cookie"}),
    "managed_cookie": frozenset({"browser"}),
    "agent_token": frozenset({"agent_run"}),
    "own_session_token": frozenset({"session"}),
    "machine_key_selector": frozenset({"operator", "machine"}),
    "api_key_selector": frozenset({"api_key"}),
    "break_glass_selector": frozenset({"break_glass"}),
}
# The caller classes that carry a session selector header, which every route refuses with this
# code unless the credential is bound to that session.
SELECTOR_CALLERS = frozenset({"machine_key_selector", "api_key_selector", "break_glass_selector"})
BOUND_CODE = "session_requires_bound_credential"
_HTTP_METHODS = frozenset({"GET", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"})
_VARIABLE = re.compile(r"\{[^{}/]+\}")


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, "the worktrees corpus has no recorded case"
    return cases


def _family_file() -> dict[str, Any]:
    document: dict[str, Any] = json.loads(FAMILY_FILE.read_text())
    return document


def _effective() -> Mapping[str, Any]:
    policy = pilot_policy.load_policy()
    return pilot_policy.effective_policy(policy, pilot_policy.load_family_policies(policy=policy))


def _tools(*blocks: str) -> list[tuple[str, str]]:
    listed = _family_file().get("tools", {})
    tools = [
        (str(entry["server"]), str(entry["tool"]))
        for block in blocks
        for entry in listed.get(block, [])
    ]
    assert tools, f"the worktrees family file lists no tool in {list(blocks)}"
    return tools


def _all_tools() -> list[tuple[str, str]]:
    return _tools(WORKTREE_BLOCK, CLONE_BLOCK)


def _tool_row(tool: tuple[str, str]) -> str:
    return f"MCP {tool[0]}:{tool[1]}"


def _tool_table(tool: tuple[str, str]) -> str:
    if tool == NOTE:
        return NOTES_TABLE
    return CLONES_TABLE if tool[0] == CLONE_SERVER else WORKTREES_TABLE


def _rows() -> list[tuple[str, str]]:
    rows = policy_rows(_family_file(), ROUTE_PREFIX)
    assert rows, f"the worktrees family file holds no {ROUTE_PREFIX} row"
    return rows


def _row_table(route: str) -> str:
    return CLONES_TABLE if route.startswith(f"{ROUTE_PREFIX}/clones") else WORKTREES_TABLE


def _cells() -> list[Cell]:
    return build_cells(FAMILY, _rows())


def _exempt_names() -> set[str]:
    """Every entry a cannot-record row of the family file names, in its item or its rows."""
    named: set[str] = set()
    for row in _family_file().get("cannot_record", []):
        named.add(str(row.get("item")))
        named.update(str(item) for item in row.get("rows", []) or [])
    return named


def _shape(method: str, route: str) -> str:
    return f"{method} {_VARIABLE.sub('*', route)}"


def _key_shape(name: str) -> str | None:
    """The row shape of an ``HTTP <METHOD> <route>`` ledger key or a ``<METHOD> <route>`` item."""
    method, _, route = name.removeprefix("HTTP ").partition(" ")
    if method not in _HTTP_METHODS or not route.startswith("/") or " " in route:
        return None
    return _shape(method, route)


def _case_shape(case: Mapping[str, Any]) -> str | None:
    key = case.get("ledger_key")
    if case.get("kind") != "http" or not isinstance(key, str):
        return None
    return _key_shape(key)


def _half_exempt(half: str, method: str, route: str, exempt: set[str]) -> bool:
    """Whether an HTTP row, or the named half of it, is satisfied by a cannot-record row."""
    shape = _shape(method, route)
    for name in exempt:
        prefix, _, rest = name.partition(" ")
        if _key_shape(name) == shape or (prefix == half and _key_shape(rest) == shape):
            return True
    return False


def _front_door(cases: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [case for case in cases if case.get("target", "front_door") != "backend"]


def _behaviour(cases: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [c for c in _front_door(cases) if not str(c["name"]).startswith(ADMISSION)]


def _invocation_arguments(case: Mapping[str, Any]) -> Mapping[str, Any]:
    invocation = case.get("invocation")
    arguments = invocation.get("arguments") if isinstance(invocation, Mapping) else None
    return arguments if isinstance(arguments, Mapping) else {}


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
    return [case for case in _front_door(cases) if _called(case) in tools]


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


def _histories() -> Mapping[str, Any]:
    histories = pilot_family.startup(FAMILY).get("git_histories")
    return histories if isinstance(histories, Mapping) else {}


def _seeded_history(case: Mapping[str, Any]) -> str | None:
    """The startup history a case's ``git`` seed builds, or None when it seeds no repository."""
    for step in case.get("seed") or []:
        if isinstance(step, Mapping) and isinstance(step.get("git"), str):
            return str(step["git"])
    return None


def _unseeded(cases: list[dict[str, Any]]) -> list[str]:
    """The successful cases among ``cases`` that build no history the startup declares."""
    histories = _histories()
    return [
        str(case["name"])
        for case in cases
        if not _refused(case) and _seeded_history(case) not in histories
    ]


def _missing_tool_outcomes(tools: list[tuple[str, str]]) -> list[str]:
    cases = _cases()
    exempt = _exempt_names()
    missing: list[str] = []
    for tool in tools:
        row = _tool_row(tool)
        if row in exempt:
            continue
        outcomes = {not _refused(case) for case in _calls(cases, tool)}
        if True not in outcomes and f"{SUCCESS} {row}" not in exempt:
            missing.append(f"{row}: no success")
        if False not in outcomes and f"{REFUSAL} {row}" not in exempt:
            missing.append(f"{row}: no refusal")
    return missing


def _missing_row_outcomes(rows: list[tuple[str, str]]) -> list[str]:
    cases = _behaviour(_cases())
    exempt = _exempt_names()
    missing: list[str] = []
    for method, route in rows:
        shape = _shape(method, route)
        outcomes = {pilot_family.succeeded(case) for case in cases if _case_shape(case) == shape}
        if True not in outcomes and not _half_exempt(SUCCESS, method, route, exempt):
            missing.append(f"{method} {route}: no success")
        if False not in outcomes and not _half_exempt(REFUSAL, method, route, exempt):
            missing.append(f"{method} {route}: no refusal")
    return missing


def _row_cases(cases: list[dict[str, Any]], row: tuple[str, str]) -> list[dict[str, Any]]:
    shape = _shape(*row)
    return [case for case in cases if _case_shape(case) == shape]


def _body(case: Mapping[str, Any]) -> Any:
    response = case.get("response")
    return response.get("body") if isinstance(response, Mapping) else None


def _body_codes(case: Mapping[str, Any]) -> set[str]:
    """The error codes an HTTP body carries, at its top level or under ``detail``."""
    body = _body(case)
    found: set[str] = set()
    for part in (body, body.get("detail") if isinstance(body, Mapping) else None):
        if not isinstance(part, Mapping):
            continue
        for key in ("code", "error_code"):
            if isinstance(part.get(key), str):
                found.add(str(part[key]))
    return found


def _reach_problems(case: Mapping[str, Any]) -> list[str]:
    """How a case misses the run and terminal checks: an uncompared table or a recorded row."""
    wrong = [
        f"{case['name']}: no {table} delta is compared"
        for table in REACH_TABLES
        if not _compared(case, table)
    ]
    touched = {
        table
        for part in ("added", "removed", "changed")
        for table, _row in pilot_family.recorded_rows(case, part)
    }
    reached = sorted(t for t in touched if t == RUN_TABLE or t.startswith(TERMINAL_TABLE_PREFIX))
    if reached:
        wrong.append(f"{case['name']}: records rows in {reached}")
    return wrong


def _request(case: Mapping[str, Any]) -> Mapping[str, Any]:
    request = case.get("request")
    return request if isinstance(request, Mapping) else {}


def _sends_selector(case: Mapping[str, Any]) -> bool:
    headers = _request(case).get("headers")
    sent = {str(name).lower() for name in (headers if isinstance(headers, Mapping) else ())}
    return any(header.lower() in sent for header in SESSION_SELECTOR_HEADERS)


def _credential_mismatch(case: Mapping[str, Any], cell: Cell) -> list[str]:
    """How a cell's case misses its caller class: the credential kind and the selector header."""
    wrong: list[str] = []
    kind = str(case.get("credential", "none")).partition(":")[0]
    if kind not in CALLER_CREDENTIALS[cell.caller]:
        wrong.append(f"{cell.case_name} sends a {kind!r} credential, not a {cell.caller} one")
    if _sends_selector(case) != (cell.caller in SELECTOR_CALLERS):
        wrong.append(f"{cell.case_name} does not match its caller's session selector header")
    return wrong


def _route_known(policy: Mapping[str, Any], method: str, path: str) -> bool:
    return any(
        pair.get("method") in (method, "*") and pilot_policy.route_matches(pair["route"], path)
        for pairs in policy.get("routes", {}).values()
        for pair in pairs
    )


# Family-wide checks.


def test_worktrees_family_in_manifest() -> None:
    cases = _cases()
    manifest = pilot_family.manifest()
    declared = manifest.get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        "the manifest does not declare the worktrees family as a python proxy family"
    )
    assert FAMILY in manifest.get("shared_families", []), "the worktrees family is not shared"
    wrong = [c["name"] for c in cases if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"worktrees cases outside the family prefix: {wrong}"


def test_worktrees_definitions_synthetic_and_inventory_holds(tmp_path: Path) -> None:
    _cases()
    entry = pilot_family.startup(FAMILY)
    agents = {str(a["name"]): a for a in pilot_family.definitions(entry, "agents")}
    foreign = [name for name in agents if name != "default" and not name.startswith("synthetic-")]
    assert not foreign, f"worktrees startup agents that are not synthetic: {foreign}"
    for agent in agents.values():
        AgentDefinitionBody.model_validate(agent["definition"])
    for kind in ("rules", "pipelines"):
        names = pilot_family.definition_names(entry, kind)
        wrong = sorted(name for name in names if not name.startswith("synthetic-"))
        assert not wrong, f"worktrees startup {kind} that are not synthetic: {wrong}"
    check = pilot_family.check_inventory(entry, tmp_path)
    assert check.undeclared == (), (
        f"undeclared rows after the worktrees startup: {check.undeclared}"
    )
    assert check.control_flagged, "the inventory check misses an undeclared row"


def test_worktrees_startup_declares_git_histories_with_expected_shas() -> None:
    _cases()
    histories = _histories()
    assert histories, "the worktrees startup declares no git history"
    wrong = [
        str(name)
        for name, history in histories.items()
        if not isinstance(history, Mapping)
        or not history.get("commits")
        or len(history.get("expected_shas") or []) != len(history.get("commits") or [])
    ]
    assert not wrong, f"worktrees histories without one expected SHA per commit: {wrong}"


# Tool schemas and their hashes.


def test_every_worktree_and_clone_tool_schema_recorded() -> None:
    schemas = _schema_cases(_cases())
    missing: list[str] = []
    for tool in _all_tools():
        case = schemas.get(tool)
        if case is None:
            missing.append(f"{tool[0]}:{tool[1]}: no schema case")
            continue
        recorded = _schema_tool(case)
        if not pilot_family.succeeded(case) or recorded is None:
            missing.append(f"{case['name']}: the schema answer holds no tool")
        elif recorded.get("name") != tool[1] or not isinstance(recorded.get("inputSchema"), dict):
            missing.append(f"{case['name']}: the answer is not {tool[1]}'s input schema")
    assert not missing, f"worktree and clone tools without their recorded input schema: {missing}"


def test_schema_cases_precede_every_tool_call() -> None:
    cases = _cases()
    first_call = next((i for i, case in enumerate(cases) if _called(case) is not None), None)
    assert first_call is not None, "no worktrees case calls a tool"
    assert any(_schema_target(case) is not None for case in cases[:first_call]), (
        "no schema case is recorded before the first tool call"
    )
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
    expected = {f"{server}:{tool}" for server, tool in _all_tools()}
    assert set(tools) == expected, (
        f"schema hashes missing {sorted(expected - set(tools))}, "
        f"extra {sorted(set(tools) - expected)}"
    )
    hashes = dict(entries)
    wrong: list[str] = []
    for tool in _all_tools():
        case = schemas.get(tool)
        recorded = _schema_tool(case) if case is not None else None
        if recorded is None:
            wrong.append(f"{tool[0]}:{tool[1]}: no recorded schema to hash")
        elif hashes.get(f"{tool[0]}:{tool[1]}") != schema_hash(recorded):
            wrong.append(f"{tool[0]}:{tool[1]}: the hash differs from its recorded schema")
    assert not wrong, f"schema hashes that do not match the recordings: {wrong}"


# The worktree and clone tools.


def test_every_worktree_tool_has_success_and_refusal() -> None:
    _cases()
    missing = _missing_tool_outcomes(_tools(WORKTREE_BLOCK))
    assert not missing, f"worktree tools without a success and a refusal case: {missing}"


def test_every_clone_tool_has_success_and_refusal() -> None:
    _cases()
    missing = _missing_tool_outcomes(_tools(CLONE_BLOCK))
    assert not missing, f"clone tools without a success and a refusal case: {missing}"


def test_every_tool_refusal_recorded_or_named() -> None:
    cases = _cases()
    exempt = _exempt_names()
    missing: list[str] = []
    for tool, items in REFUSALS.items():
        calls = _calls(cases, tool)
        for item, matcher in items.items():
            if any(_matches(case, matcher) for case in calls):
                continue
            if (tool, item) in NEVER_EXEMPT or f"{tool[1]} {item}" not in exempt:
                missing.append(f"{tool[1]} {item}")
    assert not missing, f"worktree tool refusals neither recorded nor named: {missing}"


def test_refused_note_writes_store_no_note() -> None:
    refused = [case for case in _calls(_cases(), NOTE) if _refused(case)]
    assert refused, "no refused worktree note write is recorded"
    wrong: list[str] = []
    for case in refused:
        if not _compared(case, NOTES_TABLE):
            wrong.append(f"{case['name']}: no {NOTES_TABLE} delta is compared")
        elif pilot_family.has_recorded_delta(case):
            wrong.append(f"{case['name']}: records a row change")
    assert not wrong, f"refused note writes that stored a note: {wrong}"


def test_git_tool_successes_build_a_declared_history() -> None:
    cases = _cases()
    calls = _calls(cases, *(GIT_TOOLS - DAEMON_CHECKOUT_TOOLS))
    assert calls, "no worktrees case calls a tool that runs git"
    wrong = _unseeded(calls)
    assert not wrong, f"git tool successes that build no declared history: {wrong}"
    shared = [
        str(case["name"])
        for case in _calls(cases, *DAEMON_CHECKOUT_TOOLS)
        if not _refused(case) and case.get("daemon") != "own"
    ]
    assert not shared, f"successes in the daemon's checkout that share a daemon: {shared}"


def test_tool_writes_compare_their_table() -> None:
    cases = _cases()
    wrong: list[str] = []
    for tool in _all_tools():
        if tool in READ_TOOLS:
            continue
        table = _tool_table(tool)
        calls = _calls(cases, tool)
        if not calls:
            wrong.append(f"{tool[0]}:{tool[1]}: no case calls the write tool")
        for case in calls:
            if not _compared(case, table):
                wrong.append(f"{case['name']}: no {table} delta is compared")
            elif tool in CREATE_TOOLS and not _refused(case) and _added(case, table) != 1:
                wrong.append(f"{case['name']}: adds {_added(case, table)} {table} rows, not one")
    assert not wrong, f"worktree and clone writes without their compared table: {wrong}"


def test_read_tools_change_nothing() -> None:
    reads = _calls(_cases(), *READ_TOOLS)
    assert reads, "no worktree or clone read is recorded"
    wrong: list[str] = []
    for case in reads:
        called = _called(case)
        table = _tool_table(called) if called is not None else WORKTREES_TABLE
        if not _compared(case, table):
            wrong.append(f"{case['name']}: no {table} delta is compared")
        if pilot_family.has_recorded_delta(case):
            wrong.append(f"{case['name']}: records a row change")
    assert not wrong, f"worktree and clone reads with a side effect: {wrong}"


def test_merge_advisory_only_on_a_successful_merge() -> None:
    merges = _calls(_cases(), MERGE)
    exempt = _exempt_names()
    succeeded = [case for case in merges if not _refused(case)]
    assert succeeded or f"{SUCCESS} {_tool_row(MERGE)}" in exempt or _tool_row(MERGE) in exempt, (
        "no successful worktree merge is recorded, and no row names it"
    )
    wrong: list[str] = []
    for case in merges:
        answer = _answer(case)
        fields = answer if isinstance(answer, Mapping) else {}
        if _refused(case):
            carried = [field for field in ADVISORY_FIELDS if field in fields]
            if carried:
                wrong.append(f"{case['name']}: a refusal carries {carried}")
        elif not isinstance(fields.get("cutover_required"), bool):
            wrong.append(f"{case['name']}: the merge answer carries no cutover_required flag")
    assert not wrong, f"merge answers with a misplaced cutover advisory: {wrong}"


# The source-control HTTP rows.


def test_every_source_control_row_has_success_and_refusal() -> None:
    _cases()
    missing = _missing_row_outcomes(_rows())
    assert not missing, f"source-control rows without a success and a refusal case: {missing}"


def test_source_control_route_refusals_recorded_or_named() -> None:
    cases = _behaviour(_cases())
    exempt = _exempt_names()
    missing: list[str] = []
    for row, refusals in ROW_REFUSALS.items():
        on_row = _row_cases(cases, row)
        for status, text in refusals.items():
            if f"{row[0]} {row[1]} {status}" in exempt:
                continue
            answered = [
                case
                for case in on_row
                if str(pilot_family.http_status(case)) == status and text in json.dumps(_body(case))
            ]
            if not answered:
                missing.append(f"{row[0]} {row[1]} {status} {text}")
    assert not missing, f"source-control route refusals with no recorded case: {missing}"


def test_git_row_successes_build_a_declared_history() -> None:
    cases = _behaviour(_cases())
    on_rows = [case for row in sorted(GIT_ROWS) for case in _row_cases(cases, row)]
    assert on_rows, "no source-control case is sent to a row that runs git"
    wrong = _unseeded(on_rows)
    assert not wrong, f"git row successes that build no declared history: {wrong}"


def test_source_control_writes_compare_their_table() -> None:
    cases = _behaviour(_cases())
    wrong: list[str] = []
    for method, route in _rows():
        if method in READ_METHODS:
            continue
        table = _row_table(route)
        sent = _row_cases(cases, (method, route))
        if not sent:
            wrong.append(f"{method} {route}: no case is sent to the write row")
        for case in sent:
            if not _compared(case, table):
                wrong.append(f"{case['name']}: no {table} delta is compared")
    assert not wrong, f"source-control writes without their compared table: {wrong}"


# The source-control admission cells.


def test_every_source_control_admission_cell_recorded() -> None:
    by_name = {str(case["name"]): case for case in _cases()}
    exempt = _exempt_names()
    cells = _cells()
    missing: list[str] = []
    for cell in cells:
        case = by_name.get(cell.case_name)
        if case is None:
            if cell.case_name not in exempt:
                missing.append(cell.case_name)
            continue
        if _case_shape(case) != _shape(cell.method, cell.route):
            missing.append(f"{cell.case_name} is sent to another row")
        missing.extend(_credential_mismatch(case, cell))
    assert not missing, f"{len(missing)} of {len(cells)} source-control admission cells: {missing}"


def test_source_control_admission_cases_are_cells_of_the_inventory() -> None:
    names = {cell.case_name for cell in _cells()}
    admission = [str(case["name"]) for case in _cases() if str(case["name"]).startswith(ADMISSION)]
    assert admission, "no source-control admission case is recorded"
    stray = sorted(name for name in admission if name not in names)
    assert not stray, f"source-control admission cases outside the inventory's cells: {stray}"


def test_selector_cells_refused_as_unbound_credentials() -> None:
    by_name = {str(case["name"]): case for case in _cases()}
    recorded = [
        by_name[cell.case_name]
        for cell in _cells()
        if cell.caller in SELECTOR_CALLERS and cell.case_name in by_name
    ]
    assert recorded, "no session selector cell of the source-control matrix is recorded"
    wrong = [
        f"{case['name']} answers {pilot_family.http_status(case)} {sorted(_body_codes(case))}"
        for case in recorded
        if pilot_family.http_status(case) != 403 or BOUND_CODE not in _body_codes(case)
    ]
    assert not wrong, f"selector cells not refused as unbound credentials: {wrong}"


def test_write_cells_reach_no_run_or_terminal() -> None:
    by_name = {str(case["name"]): case for case in _cases()}
    recorded = [
        by_name[cell.case_name]
        for cell in _cells()
        if cell.method not in READ_METHODS and cell.case_name in by_name
    ]
    assert any(pilot_family.succeeded(case) for case in recorded), (
        "no admitted write cell of the source-control matrix is recorded"
    )
    wrong = [problem for case in recorded for problem in _reach_problems(case)]
    assert not wrong, f"source-control write cells that reach a run or a terminal: {wrong}"


# Family-wide checks over every case.


def test_worktrees_replay_target_in_the_time_gate() -> None:
    _cases()
    targets = tuple(getattr(pilot_time_gate, TIME_TARGETS, ()))
    for target in (FAMILY, f"{FAMILY}_http"):
        assert target in targets, f"the {target} replay target is not in the time gate"
        assert target not in pilot_time_gate.TARGETS, f"the {target} target is in the pilot sum"


def test_worktrees_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, "the worktrees pin module is absent"
    assert sorted(pinned) == sorted(files), "the worktrees pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), "worktrees is not in the full pin"


def test_worktrees_cases_pass_pilot_lint_and_send_policy() -> None:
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
        if case.get("kind") == "http" and _request(case):
            steps.append(_request(case))
        for step in steps:
            if not _route_known(policy, str(step.get("method")), str(step.get("path"))):
                found.append(f"{step.get('method')} {step.get('path')} is not inventoried")
        for tool in (_called(case), _schema_target(case)):
            if tool is not None and tool not in tools:
                found.append(f"{tool[0]}:{tool[1]} is not inventoried")
        if found:
            problems[str(case["name"])] = found
    assert not problems, f"worktrees cases the pilot lint or send policy refuses: {problems}"


def test_worktrees_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"worktrees files name bundled definitions: {findings}"


def test_worktrees_global_state_cases_scoped_or_isolated() -> None:
    problems = pilot_scan.check_global_state(FAMILY, cases=_cases())
    assert not problems, f"worktrees cases touching global state: {problems}"


def test_sentinel_worktrees_family_holds_no_server_minted_value() -> None:
    hits = pilot_scan.scan_dirs(pilot_family.family_files(_cases(), (FAMILY,)))
    assert not hits, f"worktrees files hold refused shapes: {hits}"
