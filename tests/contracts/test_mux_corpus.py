"""The mux corpus: the external MCP pool over scripted stdio and streamable HTTP fixture servers.

Two parts. The fixture servers under ``tests/contracts/fixtures/mcp/`` are checked as programs:
each runs by path under ``python -I`` and is driven through the pool's own transport
connections, so what the daemon will launch is what is tested. The corpus checks read the
committed mux family and first require its cases to exist, so none passes on an absent corpus.
They cover the external MCP pool's ledger rows (the registry routes and tools, status, refresh,
the bridge routes and the WS tool call), the pool over both transports, the lazy first connect and
the open circuit breaker. The output repair checks come last: instances of the template repair is
gated on, served by the stdio fixture, declared with their mode and null policy in the manifest's
fixture seed and proved to be of that template by a recorded server listing, each called under
strict, repair and off with the drop and empty null policies, plus a fall-open and an error
result that repair skips. The pilot's proxied gateway rows on its own fixture server stay the
pilot's; this family names none of its servers.
"""

from __future__ import annotations

import copy
import importlib.util
import json
import re
import subprocess
import sys
import time
import traceback
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from types import ModuleType
from typing import Any

import anyio
import pytest
from mcp.types import CallToolResult

from gobby.mcp_proxy.models import MCPServerConfig
from gobby.mcp_proxy.services import output_repair
from gobby.mcp_proxy.transports.http import HTTPTransportConnection
from gobby.mcp_proxy.transports.stdio import StdioTransportConnection
from tests.contracts import pilot_family
from tests.contracts.comms.credential_scan import find_credential_shapes
from tests.contracts.recorder_v3_mcp_fixtures import MCP_FIXTURES_KEY
from tests.contracts.rules_corpus import find_bundled_name_mentions_in_texts

FAMILY = "mux"
PIN = ("mux", "MUX")
FIXTURE_DIR = pilot_family.CONTRACTS_DIR / "fixtures" / "mcp"
STDIO_SERVER = FIXTURE_DIR / "stdio_server.py"
HTTP_SERVER = FIXTURE_DIR / "http_server.py"
SCRIPTS_DIR = FIXTURE_DIR / "scripts"
FAMILY_POLICY = pilot_family.CONTRACTS_DIR / "family_policy" / "mux.json"
FAMILY_POLICY_KEYS = frozenset({"family", "cannot_record", "admits", "routes", "tools"})
# The fixture servers the family's cases add to the pool, by their scripted names.
STDIO_FIXTURE = "mux-stdio"
HTTP_FIXTURE = "mux-http"
REFUSING_FIXTURE = "mux-stdio-refusing"
# The stdio fixture that serves every instance of the template output repair is gated on.
GATED_FIXTURE = "mux-gated"
FIXTURES = (STDIO_FIXTURE, HTTP_FIXTURE, REFUSING_FIXTURE, GATED_FIXTURE)
# The pilot's own fixture server, whose proxied rows this family never records again.
PILOT_FIXTURE = "corpus-stdio"
# The ledger selectors of the external MCP pool entries in docs/port/map-v2.md.
MUX_SELECTORS = (
    r"^HTTP GET /api/mcp/status$",
    r"^HTTP POST /api/mcp/refresh$",
    r"^HTTP \S+ /api/mcp/bridge/",
    r"^WS message tool_call$",
    r"^HTTP \S+ /api/mcp/(servers|templates)",
    r"^MCP (HTTP|stdio) gobby:(add_mcp_server|import_mcp_server|list_mcp_servers|remove_mcp_server)$",
)
# The rows with a refusal branch a request reaches; each needs a failure case beside its success.
FAILURE_ROWS = frozenset(
    {
        "HTTP POST /api/mcp/servers",
        "HTTP POST /api/mcp/servers/import",
        "HTTP PUT /api/mcp/servers/{name}",
        "HTTP PATCH /api/mcp/servers/{name}",
        "HTTP DELETE /api/mcp/servers/{name}",
        "HTTP POST /api/mcp/refresh",
        "HTTP POST /api/mcp/bridge/ready",
        "WS message tool_call",
        "MCP HTTP gobby:add_mcp_server",
        "MCP HTTP gobby:import_mcp_server",
        "MCP HTTP gobby:remove_mcp_server",
    }
)
# The advertised stdio registry tools Python refuses for every caller: a session-bound CLI is
# refused route_not_permitted and an unbound one session_credential_unbound. The port admits them
# for an agent with a session, so each row records only Python's refusals, every one tagged
# known_bad_candidate, and needs no success case.
KNOWN_BAD_ROWS = frozenset(
    {
        "MCP stdio gobby:add_mcp_server",
        "MCP stdio gobby:import_mcp_server",
        "MCP stdio gobby:remove_mcp_server",
    }
)
KNOWN_BAD_REFUSALS = ("route_not_permitted", "session_credential_unbound")
ADD_ROWS = frozenset({"HTTP POST /api/mcp/servers", "MCP HTTP gobby:add_mcp_server"})
CALL_ROWS = frozenset(
    {
        "MCP HTTP gobby:call_tool",
        "HTTP POST /api/mcp/tools/call",
        "HTTP POST /api/mcp/{server_name}/tools/{tool_name}",
        "WS message tool_call",
    }
)
STATUS_ROW = "HTTP GET /api/mcp/status"
# The import route and tool whose network-bound sources the family file indexes.
IMPORT_ROUTE = "POST /api/mcp/servers/import"
IMPORT_TOOL = "gobby:import_mcp_server"
SCRIPT: dict[str, Any] = {
    "server": {"name": "probe-fixture", "version": "1.0.0"},
    "tools": [
        {
            "name": "echo",
            "description": "Echo the text argument.",
            "input_schema": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
            },
            "reply": {"echo": "text"},
        },
        {
            "name": "fixed",
            "description": "Fixed text.",
            "input_schema": {"type": "object", "properties": {}},
            "reply": {"text": "fixed-reply"},
        },
        {
            "name": "shaped",
            "description": "Structured.",
            "input_schema": {"type": "object", "properties": {}},
            "reply": {"structured": {"n": 1}},
        },
        {
            "name": "broken",
            "description": "An error result.",
            "input_schema": {"type": "object", "properties": {"why": {"type": "string"}}},
            "reply": {"error": "scripted"},
        },
    ],
}
SCRIPTED_SCHEMAS = {str(tool["name"]): tool["input_schema"] for tool in SCRIPT["tools"]}
CALL_TIMEOUT_SECONDS = 30.0
READY_CAP_SECONDS = 20.0
# Output repair: the committed API spec document the repair instances name as their spec, the
# output_validation choices of the gated template and the two null policies. The listing route
# shows only secret references in template_values, so each instance's mode and null policy are
# read from its fixture seed entry, which names the template and its template_values.
REPAIR_SPEC = FIXTURE_DIR / f"{output_repair.OPENAPI_TEMPLATE}_spec.json"
SEED_TEMPLATE_KEY = "template"
SEED_VALUES_KEY = "template_values"
SPEC_PATH_PARAM = "spec_path"
STRICT_MODE = "strict"
OFF_MODE = "off"
VALIDATION_MODES = (STRICT_MODE, output_repair.REPAIR_MODE, OFF_MODE)
NULL_POLICIES = (output_repair.NULL_POLICY_DROP, output_repair.NULL_POLICY_EMPTY)
# The deviation action each null policy reports for a null where the schema wants a value.
NULL_ACTIONS = {
    output_repair.NULL_POLICY_DROP: "dropped",
    output_repair.NULL_POLICY_EMPTY: "replaced_with_empty",
}
LISTING_ROW = "HTTP GET /api/mcp/servers"
REPAIR_CALL_ROWS = frozenset(
    {"HTTP POST /api/mcp/tools/call", "HTTP POST /api/mcp/{server_name}/tools/{tool_name}"}
)
NAMED_CALL_PATH = re.compile(r"/api/mcp/(?P<server>[^/]+)/tools/(?P<tool>[^/]+)")


def _load(path: Path) -> ModuleType:
    spec = importlib.util.spec_from_file_location(f"mux_fixture_{path.stem}", path)
    assert spec is not None and spec.loader is not None, f"{path} does not load as a module"
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _write_script(tmp_path: Path, script: Mapping[str, Any]) -> Path:
    path = tmp_path / "script.json"
    path.write_text(json.dumps(script), encoding="utf-8")
    return path


async def _drive(connection: Any) -> dict[str, Any]:
    """List the tools and call each scripted reply kind through one pool connection."""
    with anyio.fail_after(CALL_TIMEOUT_SECONDS):
        session = await connection.connect()
        try:
            listed = await session.list_tools()
            echo = await session.call_tool("echo", {"text": "hello"})
            fixed = await session.call_tool("fixed", {})
            shaped = await session.call_tool("shaped", {})
            broken = await session.call_tool("broken", {})
        finally:
            await connection.disconnect()
    return {
        "tools": [tool.name for tool in listed.tools],
        "schemas": {tool.name: tool.input_schema for tool in listed.tools},
        "echo": [item.text for item in echo.content],
        "fixed": [item.text for item in fixed.content],
        "shaped": shaped.structured_content,
        "broken": (broken.is_error, [item.text for item in broken.content]),
    }


async def _outcome(connection: Any) -> dict[str, Any] | str:
    try:
        return await _drive(connection)
    except Exception as error:  # the observed failure is what the assertion reports
        return f"{type(error).__name__}: {error}"


def _assert_scripted(observed: dict[str, Any] | str, transport: str) -> None:
    assert isinstance(observed, dict), f"the {transport} fixture server did not serve: {observed}"
    assert observed["tools"] == ["echo", "fixed", "shaped", "broken"], observed["tools"]
    assert observed["schemas"] == SCRIPTED_SCHEMAS, (
        f"the {transport} fixture lists input schemas {observed['schemas']}, not the scripted ones"
    )
    assert observed["echo"] == ["hello"], f"echo answered {observed['echo']}"
    assert observed["fixed"] == ["fixed-reply"], f"fixed answered {observed['fixed']}"
    assert observed["shaped"] == {"n": 1}, f"shaped answered {observed['shaped']}"
    assert observed["broken"] == (True, ["scripted"]), f"broken answered {observed['broken']}"


def test_script_problems_name_each_malformed_field(tmp_path: Path) -> None:
    module = _load(STDIO_SERVER)
    assert module.script_problems(SCRIPT) == [], "a well-formed script reports problems"
    malformed = {
        "server": {"version": "1.0.0"},
        "tools": [
            {"name": "echo", "reply": {"echo": "text", "text": "both"}},
            {"name": "echo", "reply": {"shout": "x"}},
            {"reply": {"text": "nameless"}},
        ],
        "extra": True,
    }
    problems = " ".join(module.script_problems(malformed))
    for named in ("extra", "server.name", "duplicate", "shout", "exactly one", "tools[2].name"):
        assert named in problems, f"{named!r} not named in {problems!r}"
    with pytest.raises(module.ScriptError, match="server.name"):
        module.load_script(_write_script(tmp_path, malformed))


def test_script_problems_name_each_tool_without_an_object_input_schema(tmp_path: Path) -> None:
    module = _load(STDIO_SERVER)
    tools = [dict(tool) for tool in SCRIPT["tools"]]
    del tools[1]["input_schema"]
    tools[2]["input_schema"] = "object"
    tools[3]["input_schema"] = {"type": "array", "items": {"type": "string"}}
    problems = " ".join(module.script_problems({**SCRIPT, "tools": tools}))
    for named in ("tools[1].input_schema", "tools[2].input_schema", "tools[3].input_schema"):
        assert named in problems, f"{named!r} not named in {problems!r}"
    assert "tools[0]" not in problems, f"the well-formed echo tool is named in {problems!r}"
    with pytest.raises(module.ScriptError, match=r"tools\[1\]\.input_schema"):
        module.load_script(_write_script(tmp_path, {**SCRIPT, "tools": tools}))


async def test_stdio_fixture_serves_its_script_through_the_pool_connection(tmp_path: Path) -> None:
    config = MCPServerConfig(
        name="probe-fixture",
        project_id="p",
        transport="stdio",
        command=sys.executable,
        args=["-I", str(STDIO_SERVER), str(_write_script(tmp_path, SCRIPT))],
        connect_timeout=CALL_TIMEOUT_SECONDS,
    )
    connection = StdioTransportConnection(config, stdio_errlog_path=str(tmp_path / "err.log"))
    _assert_scripted(await _outcome(connection), "stdio")


def test_stdio_fixture_refuses_to_start_when_scripted_to(tmp_path: Path) -> None:
    module = _load(STDIO_SERVER)
    script = _write_script(tmp_path, {**SCRIPT, "refuse_start": True})
    done = subprocess.run(
        [sys.executable, "-I", str(STDIO_SERVER), str(script)],
        input="",
        capture_output=True,
        text=True,
        timeout=CALL_TIMEOUT_SECONDS,
        check=False,
    )
    assert done.returncode == module.REFUSED_EXIT, (
        f"a refusing script exited {done.returncode}, not {module.REFUSED_EXIT}"
    )
    assert done.stdout == "", f"a refusing server wrote to stdout: {done.stdout!r}"


def _await_ready(process: subprocess.Popen[str], ready: Path) -> str:
    deadline = time.monotonic() + READY_CAP_SECONDS
    while time.monotonic() < deadline and process.poll() is None:
        if ready.is_file() and ready.read_text(encoding="utf-8").strip():
            break
        time.sleep(0.05)
    return ready.read_text(encoding="utf-8").strip() if ready.is_file() else ""


async def test_http_fixture_serves_its_script_over_streamable_http(tmp_path: Path) -> None:
    ready = tmp_path / "ready.txt"
    command = [sys.executable, "-I", str(HTTP_SERVER), "--script"]
    command += [str(_write_script(tmp_path, SCRIPT)), "--port", "0", "--ready-file", str(ready)]
    process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    try:
        url = _await_ready(process, ready)
        assert re.fullmatch(r"http://127\.0\.0\.1:[1-9][0-9]*/mcp", url), (
            f"the HTTP fixture wrote no loopback URL to its ready file (got {url!r}, "
            f"exit {process.poll()})"
        )
        config = MCPServerConfig(name="probe-fixture", project_id="p", transport="http", url=url)
        _assert_scripted(await _outcome(HTTPTransportConnection(config)), "http")
    finally:
        process.kill()
        process.communicate(timeout=CALL_TIMEOUT_SECONDS)


def _committed_scripts() -> dict[str, dict[str, Any]]:
    scripts = {
        path.name: json.loads(path.read_text(encoding="utf-8"))
        for path in sorted(SCRIPTS_DIR.glob("*.json"))
    }
    assert scripts, f"no fixture server script is committed under {SCRIPTS_DIR}"
    return scripts


def test_committed_scripts_name_each_fixture_and_are_well_formed() -> None:
    scripts = _committed_scripts()
    module = _load(STDIO_SERVER)
    problems = {name: found for name, s in scripts.items() if (found := module.script_problems(s))}
    assert not problems, f"committed scripts with problems: {problems}"
    names = sorted(str((s.get("server") or {}).get("name")) for s in scripts.values())
    assert names == sorted(FIXTURES), f"the committed scripts serve {names}"


def test_committed_scripts_hold_no_credential_shape_or_bundled_name() -> None:
    scripts = _committed_scripts()
    texts = [(name, json.dumps(script, sort_keys=True)) for name, script in scripts.items()]
    shapes = {label: found for label, text in texts if (found := find_credential_shapes(text))}
    assert not shapes, f"fixture scripts hold credential shapes: {shapes}"
    names = pilot_family.bundled_definition_names()
    assert names, "no bundled definition name was found"
    assert not find_bundled_name_mentions_in_texts(texts, names), "a fixture script names one"


def _cases() -> list[dict[str, Any]]:
    cases = pilot_family.family_cases(FAMILY)
    assert cases, f"the {FAMILY} corpus has no recorded case"
    return cases


def _family_policy() -> dict[str, Any]:
    assert FAMILY_POLICY.is_file(), f"the {FAMILY} family file {FAMILY_POLICY.name} is absent"
    document: dict[str, Any] = json.loads(FAMILY_POLICY.read_text(encoding="utf-8"))
    return document


def _frames(case: Mapping[str, Any]) -> list[dict[str, Any]]:
    response = case.get("response")
    texts = response if isinstance(response, list) else []
    return [frame for text in texts if isinstance(frame := json.loads(text), dict)]


def _body(case: Mapping[str, Any]) -> Any:
    response = case.get("response")
    return response.get("body") if isinstance(response, Mapping) else None


def _succeeded(case: Mapping[str, Any]) -> bool:
    """A recorded success: no refusal status, frame or ``success: false`` answer."""
    if case.get("kind") == "ws":
        frames = _frames(case)
        results = [frame for frame in frames if frame.get("type") == "tool_result"]
        refused = [
            frame
            for frame in results
            if isinstance(answer := frame.get("result"), Mapping) and answer.get("success") is False
        ]
        errors = [frame for frame in frames if frame.get("type") == "error"]
        return bool(results) and not refused and not errors
    body = _body(case)
    if isinstance(body, Mapping) and body.get("success") is False:
        return False
    return pilot_family.succeeded(case)


def _sent_text(case: Mapping[str, Any]) -> str:
    return json.dumps([case.get("request"), case.get("invocation")], sort_keys=True)


def _sent_field(case: Mapping[str, Any], field: str) -> Any:
    body = pilot_family.request_body(case)
    if isinstance(body, Mapping) and field in body:
        return body[field]
    arguments = (case.get("invocation") or {}).get("arguments")
    return arguments.get(field) if isinstance(arguments, Mapping) else None


def _mux_rows() -> list[str]:
    patterns = [re.compile(selector) for selector in MUX_SELECTORS]
    return [key for key in pilot_family.ledger_keys() if any(p.search(key) for p in patterns)]


def test_mux_family_declared_and_prefixed() -> None:
    declared = pilot_family.manifest().get("families", {}).get(FAMILY)
    assert declared == {"parity": "proxy", "origin": "python"}, (
        f"the manifest does not declare the {FAMILY} family as a python proxy family"
    )
    wrong = [c["name"] for c in _cases() if not str(c["name"]).startswith(f"{FAMILY}_")]
    assert not wrong, f"{FAMILY} cases outside the family prefix: {wrong}"


def test_family_file_declares_its_rows_and_cannot_record_index() -> None:
    policy = _family_policy()
    assert set(policy) <= FAMILY_POLICY_KEYS, f"unknown family file keys {sorted(policy)}"
    assert policy.get("family") == FAMILY, f"the family file names {policy.get('family')!r}"
    rows = policy.get("cannot_record") or []
    shaped = [r for r in rows if isinstance(r, dict) and set(r) >= {"item", "reason", "owner"}]
    assert rows and shaped == rows, (
        f"cannot_record rows need an item, a reason and an owner: {rows}"
    )
    declared = {
        f"{entry.get('method')} {entry.get('route')}"
        for block in (policy.get("routes") or {}).values()
        for entry in block
    } | {
        f"{entry.get('server')}:{entry.get('tool')}"
        for block in (policy.get("tools") or {}).values()
        for entry in block
    }
    assert {IMPORT_ROUTE, IMPORT_TOOL} <= declared, (
        f"the family file does not declare {IMPORT_ROUTE} and {IMPORT_TOOL}: {sorted(declared)}"
    )
    for source in ("github_url", "query"):
        named = [
            item
            for row in rows
            if IMPORT_ROUTE in (item := str(row["item"]))
            and IMPORT_TOOL in item
            and f"a {source} import" in item
        ]
        assert named, f"the network-bound {source} import has no cannot_record row of its own"
    servers = {
        str(entry.get("server"))
        for block in (policy.get("tools") or {}).values()
        for entry in block
    }
    assert {STDIO_FIXTURE, HTTP_FIXTURE} <= servers, f"the family file lists tools of {servers}"
    assert PILOT_FIXTURE not in servers, "the family file lists the pilot fixture server's tools"


def test_every_mux_row_has_its_cases_or_a_cannot_record_row() -> None:
    rows = _mux_rows()
    assert len(rows) == 20, f"the pool selectors match {len(rows)} ledger rows: {rows}"
    cases = _cases()
    indexed = {str(row["item"]) for row in _family_policy().get("cannot_record") or []}
    missing: list[str] = []
    for key in rows:
        mine = [case for case in cases if case.get("ledger_key") == key]
        if key in indexed:
            continue
        if key in KNOWN_BAD_ROWS:
            tagged = [case for case in mine if _known_bad(case) and not _succeeded(case)]
            if not mine or tagged != mine:
                missing.append(f"{key}: only tagged known_bad_candidate refusals")
            continue
        if not any(_succeeded(case) for case in mine):
            missing.append(f"{key}: success")
        if key in FAILURE_ROWS and all(_succeeded(case) for case in mine):
            missing.append(f"{key}: failure")
    assert not missing, f"{FAMILY} rows without their cases: {missing}"


def test_ws_tool_call_failure_is_a_refused_tool_result() -> None:
    refused = [
        str(case["name"])
        for case in _cases()
        if case.get("kind") == "ws"
        and not _succeeded(case)
        and any(
            frame.get("type") == "tool_result"
            and isinstance(answer := frame.get("result"), Mapping)
            and answer.get("success") is False
            for frame in _frames(case)
        )
    ]
    assert refused, f"no {FAMILY} WS case records a tool_result frame answering success: false"


def _known_bad(case: Mapping[str, Any]) -> bool:
    return any(str(tag).startswith("known_bad_candidate:") for tag in case.get("tags") or [])


@pytest.mark.parametrize("row", sorted(KNOWN_BAD_ROWS))
def test_known_bad_stdio_rows_record_each_refusal_class(row: str) -> None:
    mine = [case for case in _cases() if case.get("ledger_key") == row]
    indexed = {str(entry["item"]) for entry in _family_policy().get("cannot_record") or []}
    assert mine, f"{row} has no case"
    assert row not in indexed, f"a cannot_record row closes the known-bad row {row}"
    for refusal in KNOWN_BAD_REFUSALS:
        found = [case for case in mine if refusal in json.dumps(case.get("response"))]
        assert found, f"no {row} case records Python's {refusal} refusal"
    unmarked = [str(case["name"]) for case in mine if not _known_bad(case) or _succeeded(case)]
    assert not unmarked, f"{row} cases that are not tagged known-bad refusals: {unmarked}"


@pytest.mark.parametrize(
    ("transport", "fixture"), [("stdio", STDIO_FIXTURE), ("http", HTTP_FIXTURE)]
)
def test_pool_adds_and_calls_each_fixture_transport(transport: str, fixture: str) -> None:
    cases = _cases()
    added = [
        str(case["name"])
        for case in cases
        if case.get("ledger_key") in ADD_ROWS
        and _succeeded(case)
        and _sent_field(case, "transport") == transport
        and fixture in _sent_text(case)
    ]
    assert added, f"no {FAMILY} case adds the {transport} fixture server {fixture}"
    called = [
        str(case["name"])
        for case in cases
        if case.get("ledger_key") in CALL_ROWS and _succeeded(case) and fixture in _sent_text(case)
    ]
    assert called, f"no {FAMILY} case calls a tool of the {transport} fixture server {fixture}"


def _health_states(fixture: str) -> list[str]:
    states: list[str] = []
    for case in _cases():
        body = _body(case)
        health = body.get("server_health") if isinstance(body, Mapping) else None
        if case.get("ledger_key") == STATUS_ROW and isinstance(health, Mapping):
            entry = health.get(fixture)
            if isinstance(entry, Mapping):
                states.append(str(entry.get("state")))
    return states


@pytest.mark.parametrize("fixture", [STDIO_FIXTURE, HTTP_FIXTURE])
def test_status_records_the_lazy_first_connect(fixture: str) -> None:
    states = _health_states(fixture)
    connected = [index for index, state in enumerate(states) if state == "connected"]
    assert connected and any(state != "connected" for state in states[: connected[0]]), (
        f"no status case shows {fixture} unconnected before its first connect: {states}"
    )


def test_refusing_fixture_records_failed_connects_then_the_open_breaker() -> None:
    texts = [json.dumps(case.get("response"), sort_keys=True) for case in _cases()]
    failed = [
        i for i, text in enumerate(texts) if f"Failed to connect to '{REFUSING_FIXTURE}'" in text
    ]
    opened = [
        i
        for i, text in enumerate(texts)
        if f"Circuit breaker open for '{REFUSING_FIXTURE}'" in text
    ]
    assert failed, f"no {FAMILY} case records a failed connect of {REFUSING_FIXTURE}"
    assert opened and opened[-1] > failed[0], (
        f"no {FAMILY} case after a failed connect records the open breaker of {REFUSING_FIXTURE}"
    )


def test_mux_cases_leave_the_pilot_fixture_and_the_network_alone() -> None:
    cases = _cases()
    pilot = [str(c["name"]) for c in cases if PILOT_FIXTURE in json.dumps(c)]
    assert not pilot, f"{FAMILY} cases reach the pilot fixture server: {pilot}"
    launched = [str(c["name"]) for c in cases if re.search(r"\buvx\b", json.dumps(c))]
    assert not launched, f"{FAMILY} cases launch a server through uvx: {launched}"


def test_mux_cases_hold_no_credential_shape() -> None:
    cases = _cases()
    findings = {
        str(case["name"]): shapes
        for case in cases
        if (shapes := find_credential_shapes(json.dumps(case, sort_keys=True)))
    }
    assert not findings, f"{FAMILY} cases hold credential shapes: {findings}"


def test_mux_cases_pinned() -> None:
    files = pilot_family.case_file_names(_cases())
    pinned = pilot_family.pin(*PIN)
    assert pinned is not None, f"the {FAMILY} pin module is absent"
    assert sorted(pinned) == sorted(files), f"the {FAMILY} pin differs from its case files"
    every = pilot_family.pin(None, "ALL")
    assert every is not None and set(files) <= set(every), f"{FAMILY} is not in the full pin"


def test_mux_bundled_name_scan() -> None:
    cases = _cases()
    assert pilot_family.bundled_definition_names(), "no bundled definition name was found"
    findings = pilot_family.bundled_name_findings(cases, (FAMILY,))
    assert not findings, f"{FAMILY} files name bundled definitions: {findings}"


@dataclass(frozen=True)
class RepairInstance:
    """A server of the gated template, as a recorded listing shows it."""

    mode: str
    policy: str
    transport: str


@dataclass(frozen=True)
class RepairCall:
    """A recorded tool call to a repair instance, with that instance's mode and null policy."""

    case: str
    tool: str
    mode: str
    policy: str
    result: dict[str, Any]

    @property
    def is_error(self) -> bool:
        return self.result.get("isError") is True


def _repair_index() -> output_repair.ResponseSchemaIndex:
    assert REPAIR_SPEC.is_file(), f"the repair instances' spec {REPAIR_SPEC.name} is not committed"
    document = json.loads(REPAIR_SPEC.read_text(encoding="utf-8"))
    assert isinstance(document, dict), f"{REPAIR_SPEC.name} is not a JSON object"
    return output_repair.build_schema_index(document)


def _seeded_repair_values() -> dict[str, Mapping[str, Any]]:
    """The template_values of each gated template fixture the family's seed declares, by name.

    Only an entry whose spec is the committed repair spec counts, so repair re-run here uses the
    schemas the daemon repairs against.
    """
    startup = (pilot_family.manifest().get("startup") or {}).get(FAMILY) or {}
    seeded: dict[str, Mapping[str, Any]] = {}
    for entry in startup.get(MCP_FIXTURES_KEY) or []:
        if not isinstance(entry, Mapping):
            continue
        values = entry.get(SEED_VALUES_KEY)
        if entry.get(SEED_TEMPLATE_KEY) != output_repair.OPENAPI_TEMPLATE:
            continue
        if not isinstance(values, Mapping):
            continue
        spec = values.get(SPEC_PATH_PARAM)
        if isinstance(spec, str) and PurePosixPath(spec).name == REPAIR_SPEC.name:
            seeded[str(entry.get("name"))] = values
    return seeded


def _repair_instances() -> dict[str, RepairInstance]:
    """The seeded gated template fixtures a recorded server listing shows of that template.

    The mode and null policy come from the seed entry, the transport from the listing.
    """
    seeded = _seeded_repair_values()
    instances: dict[str, RepairInstance] = {}
    for case in _cases():
        body = _body(case)
        if case.get("ledger_key") != LISTING_ROW or not isinstance(body, Mapping):
            continue
        for server in body.get("servers") or []:
            if not isinstance(server, Mapping):
                continue
            values = seeded.get(str(server.get("name")))
            if server.get("template") != output_repair.OPENAPI_TEMPLATE or values is None:
                continue
            instances[str(server.get("name"))] = RepairInstance(
                mode=str(values.get(output_repair.OUTPUT_VALIDATION_PARAM)),
                policy=str(values.get(output_repair.NULL_POLICY_PARAM)),
                transport=str(server.get("transport")),
            )
    return instances


def _call_target(case: Mapping[str, Any]) -> tuple[str, str] | None:
    request = case.get("request")
    path = str(request.get("path", "")) if isinstance(request, Mapping) else ""
    if hit := NAMED_CALL_PATH.fullmatch(path):
        return hit["server"], hit["tool"]
    body = pilot_family.request_body(case)
    if isinstance(body, Mapping):
        server, tool = body.get("server_name"), body.get("tool_name")
        if isinstance(server, str) and isinstance(tool, str):
            return server, tool
    return None


def _repair_calls() -> list[RepairCall]:
    """Every recorded REST tool call to a repair instance that answers with a call result."""
    instances = _repair_instances()
    calls: list[RepairCall] = []
    for case in _cases():
        target = _call_target(case)
        body = _body(case)
        result = body.get("result") if isinstance(body, Mapping) else None
        if case.get("ledger_key") not in REPAIR_CALL_ROWS or target is None:
            continue
        instance = instances.get(target[0])
        if instance is None or not isinstance(result, Mapping):
            continue
        calls.append(
            RepairCall(str(case["name"]), target[1], instance.mode, instance.policy, dict(result))
        )
    return calls


def _json_text(text: Any) -> Any:
    if not isinstance(text, str):
        return None
    try:
        return json.loads(text)
    except (ValueError, RecursionError):
        return None


def _reported_deviations(result: Mapping[str, Any]) -> list[Mapping[str, Any]]:
    """The schema deviations a recorded call result reports, structured or as a text item."""
    structured = result.get("structuredContent")
    holders = [structured] if isinstance(structured, Mapping) else []
    for item in result.get("content") or []:
        parsed = _json_text(item.get("text") if isinstance(item, Mapping) else None)
        if isinstance(parsed, Mapping):
            holders.append(parsed)
    found: list[Mapping[str, Any]] = []
    for holder in holders:
        reported = holder.get(output_repair.DEVIATIONS_KEY)
        if isinstance(reported, list):
            found.extend(entry for entry in reported if isinstance(entry, Mapping))
    return found


@dataclass(frozen=True)
class OfflineRepair:
    """What repair does to a recorded call result when re-run here: its deviations, or a raise."""

    deviations: tuple[Mapping[str, Any], ...] = ()
    raised: str | None = None

    @property
    def actions(self) -> set[str]:
        return {str(entry.get("action")) for entry in self.deviations}


def _raised_inside_repair(error: Exception) -> bool:
    """Whether ``error`` was raised by output_repair's own code, not at or around the call."""
    frames = traceback.extract_tb(error.__traceback__)
    repair_file = Path(output_repair.__file__).resolve()
    return bool(frames) and Path(frames[-1].filename).resolve() == repair_file


def _offline_repair(call: RepairCall, index: output_repair.ResponseSchemaIndex) -> OfflineRepair:
    """Repair re-run on the call's recorded result against the committed spec.

    A raise counts only when output_repair's own code raised it. Any other exception, such as a
    call that no longer matches repair_call_result's signature, propagates and fails the check.
    """
    output = index.tools.get(call.tool)
    if output is None:
        return OfflineRepair()
    result = CallToolResult.model_validate(copy.deepcopy(call.result))
    try:
        _repaired, deviations = output_repair.repair_call_result(
            result, output, index, null_policy=call.policy
        )
    except Exception as error:  # the raise is what the fall-open case needs repair to hit
        if not _raised_inside_repair(error):
            raise
        return OfflineRepair(raised=type(error).__name__)
    return OfflineRepair(deviations=tuple(deviations))


def _actions(deviations: list[Mapping[str, Any]]) -> set[str]:
    return {str(entry.get("action")) for entry in deviations}


def _resolve(schema: Any, document: Mapping[str, Any]) -> Any:
    """Follow local ``$ref`` pointers until a schema without one, or a pointer seen before."""
    seen: set[str] = set()
    while isinstance(schema, Mapping) and isinstance(schema.get("$ref"), str):
        ref = str(schema["$ref"])
        if not ref.startswith("#/") or ref in seen:
            break
        seen.add(ref)
        node: Any = document
        for part in ref[2:].split("/"):
            node = node.get(part.replace("~1", "/").replace("~0", "~"))
            if not isinstance(node, Mapping):
                break
        schema = node
    return schema


def _subschemas(schema: Mapping[str, Any]) -> tuple[list[Any], list[Any]]:
    """A schema's composed branches, applied at its own path, and the schemas of its values."""
    branches = [
        branch
        for key in ("allOf", "anyOf", "oneOf")
        if isinstance(schema.get(key), list)
        for branch in schema[key]
    ]
    properties = schema.get("properties")
    values = list(properties.values()) if isinstance(properties, Mapping) else []
    values.extend(schema.get(key) for key in ("items", "additionalProperties"))
    return branches, values


def _reachable_schemas(schema: Any, document: Mapping[str, Any]) -> list[Mapping[str, Any]]:
    """Every schema reachable from ``schema`` through its branches and its values' schemas."""
    found: list[Mapping[str, Any]] = []
    seen: set[int] = set()
    pending: list[Any] = [_resolve(schema, document)]
    while pending:
        node = pending.pop()
        if not isinstance(node, Mapping) or id(node) in seen:
            continue
        seen.add(id(node))
        found.append(node)
        branches, values = _subschemas(node)
        pending.extend(_resolve(child, document) for child in (*branches, *values))
    return found


def _returns_to_itself_through_a_value(
    start: Mapping[str, Any], document: Mapping[str, Any]
) -> bool:
    """Whether ``start`` reaches itself again only after descending into a value."""
    pending: list[tuple[Any, bool]] = [(start, False)]
    visited: set[tuple[int, bool]] = set()
    while pending:
        node, descended = pending.pop()
        if not isinstance(node, Mapping):
            continue
        if descended and node is start:
            return True
        if (id(node), descended) in visited:
            continue
        visited.add((id(node), descended))
        branches, values = _subschemas(node)
        pending.extend((_resolve(branch, document), descended) for branch in branches)
        pending.extend((_resolve(value, document), True) for value in values)
    return False


def _reaches_itself_through_a_value(schema: Any, document: Mapping[str, Any]) -> bool:
    """Whether some schema reachable from a response schema reaches itself through a value.

    The response schema itself counts, and so does any schema under it, such as a component that
    an inline root's property names. Such a schema recurses as deep as the value nests, so a deep
    enough value takes repair past the interpreter's recursion limit. A schema that reaches itself
    through allOf or a union alone, at the same path, is the cycle repair stops at and returns.
    """
    return any(
        _returns_to_itself_through_a_value(node, document)
        for node in _reachable_schemas(schema, document)
    )


_RECURSIVE_NODE_REF = "#/components/schemas/Node"
_RECURSIVE_NODE: dict[str, Any] = {
    "type": "object",
    "properties": {"children": {"type": "array", "items": {"$ref": _RECURSIVE_NODE_REF}}},
}


@pytest.mark.parametrize(
    ("root", "schemas", "expected"),
    [
        ({"$ref": _RECURSIVE_NODE_REF}, {"Node": _RECURSIVE_NODE}, True),
        (
            {"type": "object", "properties": {"tree": {"$ref": _RECURSIVE_NODE_REF}}},
            {"Node": _RECURSIVE_NODE},
            True,
        ),
        (
            {"$ref": "#/components/schemas/Loop"},
            {"Loop": {"type": "object", "allOf": [{"$ref": "#/components/schemas/Loop"}]}},
            False,
        ),
        (
            {"$ref": "#/components/schemas/Union"},
            {
                "Union": {"oneOf": [{"$ref": "#/components/schemas/Branch"}]},
                "Branch": {"type": "object", "allOf": [{"$ref": "#/components/schemas/Union"}]},
            },
            False,
        ),
        (
            {"type": "object", "properties": {"leaf": {"$ref": "#/components/schemas/Leaf"}}},
            {"Leaf": {"type": "array", "items": {"type": "string"}}},
            False,
        ),
    ],
    ids=[
        "ref-root-recursing-through-items",
        "inline-root-whose-property-names-a-recursive-component",
        "allof-naming-itself-at-the-same-path",
        "oneof-branch-naming-the-union-at-the-same-path",
        "acyclic",
    ],
)
def test_recursion_detector_finds_a_value_cycle_anywhere_under_the_root(
    root: dict[str, Any], schemas: dict[str, Any], expected: bool
) -> None:
    document = {"components": {"schemas": schemas}}

    assert _reaches_itself_through_a_value(root, document) is expected


def _nesting_depth(result: Mapping[str, Any]) -> int:
    """The deepest container nesting in a call result's structured content and JSON text items."""
    payloads: list[Any] = [result.get("structuredContent")]
    payloads.extend(
        _json_text(item.get("text"))
        for item in result.get("content") or []
        if isinstance(item, Mapping)
    )
    deepest = 0
    pending: list[tuple[Any, int]] = [(payload, 1) for payload in payloads]
    while pending:
        value, depth = pending.pop()
        if isinstance(value, Mapping):
            children: list[Any] = list(value.values())
        elif isinstance(value, list):
            children = value
        else:
            continue
        deepest = max(deepest, depth)
        pending.extend((child, depth + 1) for child in children)
    return deepest


@pytest.mark.parametrize(
    ("mode", "policy"), [(mode, policy) for mode in VALIDATION_MODES for policy in NULL_POLICIES]
)
def test_listing_records_each_gated_template_instance(mode: str, policy: str) -> None:
    instances = _repair_instances()
    named = sorted(
        name
        for name, instance in instances.items()
        if (instance.mode, instance.policy) == (mode, policy) and instance.transport == "stdio"
    )
    assert named, (
        f"no {MCP_FIXTURES_KEY} seed entry declares a stdio {output_repair.OPENAPI_TEMPLATE} "
        f"instance on {REPAIR_SPEC.name} with output_validation {mode} and null policy {policy} "
        f"that a recorded {LISTING_ROW} case lists of that template: {instances}"
    )


@pytest.mark.parametrize("policy", NULL_POLICIES)
def test_repair_mode_records_its_null_policy_action(policy: str) -> None:
    index = _repair_index()
    action = NULL_ACTIONS[policy]
    repaired = [
        call.case
        for call in _repair_calls()
        if (call.mode, call.policy) == (output_repair.REPAIR_MODE, policy)
        and not call.is_error
        and call.tool in index.tools
        and action in _actions(_reported_deviations(call.result))
    ]
    assert repaired, (
        f"no {FAMILY} call to a repair-mode instance with null policy {policy} records a "
        f"{action} deviation"
    )


@pytest.mark.parametrize(
    ("mode", "policy"),
    [(mode, policy) for mode in (STRICT_MODE, OFF_MODE) for policy in NULL_POLICIES],
)
def test_strict_and_off_pass_a_nonconforming_result_unchanged(mode: str, policy: str) -> None:
    index = _repair_index()
    action = NULL_ACTIONS[policy]
    unchanged = [
        call.case
        for call in _repair_calls()
        if (call.mode, call.policy) == (mode, policy)
        and not call.is_error
        and call.tool in index.tools
        and not _reported_deviations(call.result)
        and action in _offline_repair(call, index).actions
    ]
    assert unchanged, (
        f"no {FAMILY} call to a {mode} instance with null policy {policy} records a result that "
        f"repair would change with {action}, passed through with no deviations"
    )


def test_repair_falls_open_on_a_result_that_makes_repair_raise() -> None:
    """The fall-open is driven by a value nested past the recursion limit.

    A schema reachable from the tool's response schema reaches itself through an item or
    property, and the recorded value nests deeper than the interpreter's recursion limit. Each
    level costs repair more than one frame, so repair raises RecursionError inside output_repair
    whatever the caller's stack depth, in the daemon as here.
    """
    index = _repair_index()
    nested_tools = sorted(
        name
        for name, output in index.tools.items()
        if _reaches_itself_through_a_value(output.schema, index.document)
    )
    assert nested_tools, (
        f"no tool in {REPAIR_SPEC.name} has a response schema from which a schema is reachable "
        f"that reaches itself through an item or property, so no recorded value can take repair "
        f"past the recursion limit"
    )
    repair_mode = [
        call
        for call in _repair_calls()
        if call.mode == output_repair.REPAIR_MODE and not call.is_error and call.tool in index.tools
    ]
    outcomes = {call.case: _offline_repair(call, index) for call in repair_mode}
    limit = sys.getrecursionlimit()
    fell_open = sorted(
        call.case
        for call in repair_mode
        if call.tool in nested_tools
        and _nesting_depth(call.result) > limit
        and not _reported_deviations(call.result)
        and outcomes[call.case].raised == RecursionError.__name__
    )
    # A control: repair re-run on some other repair-mode result returns, so the raise belongs to
    # the fall-open result and not to every call.
    returned = sorted(case for case, outcome in outcomes.items() if outcome.raised is None)
    assert fell_open, (
        f"no {FAMILY} call to a repair-mode instance of {nested_tools} records an unrepaired "
        f"result nested deeper than the recursion limit {limit} on which repair raises "
        f"RecursionError: {outcomes}"
    )
    assert returned, (
        f"repair raises on every recorded repair-mode result {fell_open}, so none shows a fall-open"
    )


def test_repair_skips_an_error_result() -> None:
    index = _repair_index()
    skipped = [
        call.case
        for call in _repair_calls()
        if call.mode == output_repair.REPAIR_MODE
        and call.is_error
        and call.tool in index.tools
        and not _reported_deviations(call.result)
        and _offline_repair(call, index).actions
    ]
    assert skipped, (
        f"no {FAMILY} call to a repair-mode instance records an error result, nonconforming to its "
        f"spec schema, left unrepaired"
    )


def test_family_file_declares_the_repair_instances_tools() -> None:
    instances = _repair_instances()
    assert instances, (
        f"no {MCP_FIXTURES_KEY} seed entry declares an {output_repair.OPENAPI_TEMPLATE} "
        f"instance that a recorded {LISTING_ROW} case lists of that template"
    )
    declared = {
        str(entry.get("server"))
        for block in (_family_policy().get("tools") or {}).values()
        for entry in block
    }
    missing = sorted(set(instances) - declared)
    assert not missing, f"the family file lists no tools of the repair instances {missing}"
