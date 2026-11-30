"""The pilot redaction boundary: values outside their field, the proof shape, the replay pipeline.

Every secret here is generated at run time. The test hub's fixed password is never written out:
it is read from the hub guard's constants, and its encoded forms are built from them.
"""

from __future__ import annotations

import ast
import base64
import json
import os
import secrets
import subprocess
import sys
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any
from urllib.parse import quote, quote_plus

import httpx
import pytest

from tests.contracts import http_corpus, pilot_replay, pilot_scan, pilot_writer
from tests.contracts.pilot_replay import Collected, MarkerWindowError, ReplayMismatchError
from tests.contracts.recorder_v3_redact import SecretRegistry, placeholder
from tests.fixtures.hub_guard import TEST_HUB_DBNAME, TEST_HUB_PORT, TEST_HUB_USER

pytestmark = pytest.mark.unit

CONTRACTS = Path(__file__).resolve().parent
REPO_ROOT = CONTRACTS.parents[1]
HUB_PASSWORD = TEST_HUB_USER  # the shared test hub's role password is the same text as its user
RUN_DATABASE = "gobby_harness_1_0123456789ab"
SIGN_IN_ROUTE = "POST /api/auth/sign-in-link"
SIGN_IN_FIELDS = (
    {"route": SIGN_IN_ROUTE, "pointer": "/body/url", "kind": "sign_in_url"},
    {"route": SIGN_IN_ROUTE, "pointer": "/body/url", "query": "token", "kind": "sign_in_token"},
)
AFTER_SERVER = "corpus-stdio"
AFTER_TOOL = "after_fails"
AFTER_BLOCK = {
    "cases": ["synthetic_after_pass_case"],
    "server": AFTER_SERVER,
    "tool": AFTER_TOOL,
    "exception_class": "SecurityError",
}


def _proof_value() -> str:
    """A fresh value of the front-door proof shape that also holds an uppercase letter."""
    while True:
        value = secrets.token_urlsafe(32)
        if any(char.isupper() for char in value) and value[0].isalnum() and value[-1].isalnum():
            return value


def _run_database_url() -> str:
    return f"postgresql://{TEST_HUB_USER}:{HUB_PASSWORD}@127.0.0.1:{TEST_HUB_PORT}/{RUN_DATABASE}"


def _base64_forms(text: str) -> set[str]:
    raw = text.encode()
    standard = base64.b64encode(raw).decode()
    urlsafe = base64.urlsafe_b64encode(raw).decode()
    return {standard, standard.rstrip("="), urlsafe, urlsafe.rstrip("=")}


def _four_places(value: str) -> dict[str, dict[str, Any]]:
    """The same value in a body, a header, a capture and a db_delta value."""
    return {
        "body": {"response": {"status": 200, "body": {"note": f"seen {value} here"}}},
        "header": {"response": {"status": 200, "headers": {"x-note": value}}},
        "capture": {"side_effects": [{"recorded": [{"line": value}]}]},
        "db_delta": {"db_delta": [{"recorded": {"added": [{"value": value}]}}]},
    }


def _refused(payload: Any, registry: SecretRegistry, name: str = "case.json") -> bool:
    return bool(pilot_writer.refusals(CONTRACTS / "v3" / name, payload, registry=registry))


@dataclass
class _FakeDaemon:
    """A group daemon stand-in that answers from a list and records the order of events."""

    run_home: Path
    registry: SecretRegistry
    answers: list[Any]
    events: list[str] = field(default_factory=list)
    on_send: Callable[[], None] | None = None

    def send(self, case: Mapping[str, Any]) -> Any:
        self.events.append("send")
        if self.on_send is not None:
            self.on_send()
        return self.answers.pop(0)


def _http_case(name: str, body: Any) -> dict[str, Any]:
    return {
        "name": name,
        "kind": "http",
        "credential": "operator",
        "request": {"method": "POST", "path": "/api/auth/sign-in-link", "query": {}, "headers": {}},
        "response": {"status": 200, "headers": {"content-type": "application/json"}, "body": body},
        "mask": [],
    }


def test_registered_value_replaced_outside_its_field_and_in_encoded_copy() -> None:
    registry = SecretRegistry()
    token = secrets.token_urlsafe(32)
    database_url = _run_database_url()
    registry.register(token, "session_token")
    registry.register(database_url, "database_url")
    marker = placeholder("session_token")
    first = {"status": 401, "body": {"error": f"token {token} is not valid"}}
    second = {"status": 200, "headers": {"x-echo": token}, "body": {}}
    # Each comparison is made before its assert, so a failure prints no registered value.
    in_error = registry.redact(first)["body"]["error"] == f"token {marker} is not valid"
    assert in_error, "a registered value in an error text is not replaced"
    in_header = registry.redact(second)["headers"]["x-echo"] == marker
    assert in_header, "a registered value in a header of another case is not replaced"
    for form in (quote(token), quote_plus(token), *_base64_forms(token)):
        encoded = registry.redact({"copy": f"<{form}>"}) == {"copy": f"<{marker}>"}
        assert encoded, "an encoded copy of a registered value survives redaction"
    url_marker = placeholder("database_url")
    for form in (database_url, quote(database_url), quote_plus(database_url)):
        whole = registry.redact({"dsn": form}) == {"dsn": url_marker}
        assert whole, "a URL-encoded copy of the run database URL is not replaced whole"
    for form in _base64_forms(database_url):
        redacted = registry.redact({"dsn": form})
        replaced, survives = redacted == {"dsn": url_marker}, HUB_PASSWORD in str(redacted)
        assert replaced, "a base64 copy of the run URL is not replaced"
        assert not survives, "the confined password survives in a copy"


def test_proof_shaped_value_in_unlabelled_capture_refused(tmp_path: Path) -> None:
    registry = SecretRegistry()
    value = _proof_value()
    target = tmp_path / "case.json"
    capture = {"side_effects": [{"recorded": [{"unlabelled": value}]}]}
    with pytest.raises(pilot_writer.WriteRefusedError) as raised:
        pilot_writer.write_committed(target, capture, registry=registry, scratch_root=tmp_path)
    assert "outside" not in str(raised.value), "the capture is refused by its place"
    assert not target.exists(), "a refused write left a file behind"
    for place, payload in _four_places(value).items():
        refused = _refused(payload, registry)
        assert refused, f"a proof-shaped value in a {place} is not refused"
    policy = json.loads((CONTRACTS / "pilot_policy.json").read_text())
    entries = pilot_scan.load_proof_shape_allowed(policy)
    assert len(entries) == 2, "the proof-shape exemptions are not the two reviewed entries"
    for entry in entries:
        file_path = REPO_ROOT / entry.file
        reviewed = _pointer_value(json.loads(file_path.read_text()), entry.pointer)
        assert not pilot_writer.refusals(
            file_path, _at_pointer(entry.pointer, reviewed), registry=registry
        ), f"the reviewed value at {entry.file}#{entry.pointer} is refused"
        sentinel = pilot_writer.refusals(
            file_path, _at_pointer(entry.pointer, value), registry=registry
        )
        assert sentinel, f"a secret-shaped sentinel at {entry.file}#{entry.pointer} is not refused"
        assert pilot_writer.refusals(
            file_path, _at_pointer("/elsewhere", reviewed), registry=registry
        ), "the reviewed value at an unlisted pointer is not refused"
    for broken in ({"sha256": ""}, {"sha256": "ABC"}, {}):
        bad = {key: val for key, val in policy["proof_shape_allowed"][0].items() if key != "sha256"}
        with pytest.raises(pilot_scan.PolicyFileError):
            pilot_scan.load_proof_shape_allowed({"proof_shape_allowed": [{**bad, **broken}]})
    lower = value.lower().replace("-", "a").replace("_", "b")
    for neighboured in (f"name_{value}", f"{value}-2", f"gobby_{value}{'Q' * 6}"):
        refused = _refused({"field": neighboured}, registry)
        assert refused, "a proof value with neighbours passes"
    assert not _refused({"field": "a" * 5000}, registry), "a long lowercase run is refused"
    assert not _refused({"digest": secrets.token_hex(32)}, registry), "a hex digest is refused"
    assert _refused({"field": "a" * 4999 + "B"}, registry), "a long run with uppercase passes"
    linted = pilot_scan.lint_pilot_case({"name": lower[:43]})
    assert linted, "a 43-character fixture name passes"
    echoed = httpx.Response(200, headers={"X-Gobby-Front-Door": value}, json={"echo": value})
    recorded = http_corpus.normalize_response({"mask": []}, echoed)
    assert "x-gobby-front-door" not in {name.lower() for name in recorded["headers"]}
    refused = _refused({"response": recorded}, registry)
    assert refused, "an echoed proof value is not refused"
    credential_headers = {"authorization", "cookie", "set-cookie", "x-gobby-front-door"}
    allowlist = {name.lower() for name in http_corpus.RESPONSE_HEADER_ALLOWLIST}
    assert not allowlist & credential_headers, "the response header allowlist names a credential"


def _pointer_value(document: Any, pointer: str) -> Any:
    node = document
    for token in pointer.lstrip("/").split("/"):
        node = node[int(token)] if isinstance(node, list) else node[token]
    return node


def _at_pointer(pointer: str, value: Any) -> Any:
    """A minimal document holding ``value`` at ``pointer`` (list indices become lists)."""
    tokens = pointer.lstrip("/").split("/")
    node: Any = value
    for token in reversed(tokens):
        node = [*([None] * int(token)), node] if token.isdigit() else {token: node}
    return node


def test_replay_raw_token_yields_recorded_placeholder(tmp_path: Path) -> None:
    registry = SecretRegistry()
    fresh = secrets.token_urlsafe(32)
    raw = {
        "status": 200,
        "headers": {"content-type": "application/json"},
        "body": {"url": f"http://127.0.0.1:1/api/auth/sign-in?token={fresh}", "ok": True},
    }
    case = _http_case("synthetic_sign_in", {"url": placeholder("sign_in_url"), "ok": True})
    daemon = _FakeDaemon(run_home=tmp_path, registry=registry, answers=[raw, raw])
    collected = pilot_replay.collect_redact_normalize(
        case, daemon=daemon, after_pass_observation=None, response_secret_fields=SIGN_IN_FIELDS
    )
    placed, survives = collected == Collected(response=case["response"]), fresh in str(collected)
    assert placed, (
        "a server-minted token in the raw answer does not become the recorded placeholder"
    )
    assert not survives, "the raw token survives the pipeline"
    pilot_replay.replay_case(case, daemon=daemon, response_secret_fields=SIGN_IN_FIELDS)


def test_replay_refusal_names_the_secret_kind_that_remains_and_never_its_value(
    tmp_path: Path,
) -> None:
    registry = SecretRegistry()
    short = "localpass1"
    registry.confine(short, "falkordb_password")
    body = {"note": f"graph auth {short}"}
    raw = {"status": 200, "headers": {"content-type": "application/json"}, "body": body}
    daemon = _FakeDaemon(run_home=tmp_path, registry=registry, answers=[raw, raw])
    refusal = _replay_refusal(_http_case("synthetic_confined_echo", body), daemon) or ""
    named, leaked = "falkordb_password" in refusal, short in refusal
    assert (named, leaked) == (True, False), (
        f"the replay refusal does not name the remaining secret kind by kind alone: {refusal!r}"
    )


def _replay_refusal(case: Mapping[str, Any], daemon: _FakeDaemon, **options: Any) -> str | None:
    try:
        pilot_replay.replay_case(case, daemon=daemon, **options)
    except pilot_replay.ReplayMismatchError as error:
        return str(error)
    return None


OK_ANSWER = {"status": 200, "headers": {"content-type": "application/json"}, "body": {"ok": True}}


def test_replay_fails_on_a_recorded_delta_or_capture_it_did_not_compare(tmp_path: Path) -> None:
    case = _http_case("synthetic_delta", {"ok": True})
    clean = _replay_refusal(case, _FakeDaemon(tmp_path, SecretRegistry(), [OK_ANSWER]))
    assert clean is None, f"a matching answer with no recorded delta is refused: {clean}"
    for part, entry in (
        ("db_delta", {"table": "tasks", "recorded": {"added": [{"id": "@uuid:1@"}]}}),
        ("side_effects", {"channel": "pg_notify", "recorded": [{"channel": "synthetic"}]}),
    ):
        daemon = _FakeDaemon(tmp_path, SecretRegistry(), [OK_ANSWER])
        refusal = _replay_refusal({**case, part: [entry]}, daemon)
        assert refusal is not None and part in refusal, f"a recorded {part} is never compared"


def test_replay_fails_when_the_after_pass_marker_differs(tmp_path: Path) -> None:
    raw = OK_ANSWER
    tag = "observed:after_tool_raised:SecurityError"
    case = {**_http_case("synthetic_after", {"ok": True}), "tags": [tag]}
    observation = {"cases": ["synthetic_after"], "server": "corpus-stdio", "tool": "after_fails"}
    (tmp_path / "logs").mkdir()
    (tmp_path / "logs" / pilot_replay.MCP_LOG_NAME).write_text("")
    refusal = _replay_refusal(
        case, _FakeDaemon(tmp_path, SecretRegistry(), [raw]), after_pass_observation=observation
    )
    assert refusal is not None and "after_tool_raised" in refusal, (
        "a replay without the recorded after-pass marker passes"
    )


def replay_surviving_hit(run_home: Path, registered: str, unregistered: str) -> None:
    """Replay a case whose raw answer keeps an unregistered token-shaped value after redaction."""
    registry = SecretRegistry()
    registry.register(registered, "session_token")
    raw = {"status": 200, "headers": {}, "body": {"token": registered, "note": unregistered}}
    case = _http_case("synthetic_hit", {"token": placeholder("session_token"), "note": "@alias:1@"})
    daemon = _FakeDaemon(run_home=run_home, registry=registry, answers=[raw])
    pilot_replay.replay_case(case, daemon=daemon)


JUNIT_MODULE = """
import os
from pathlib import Path
from tests.contracts.test_pilot_boundary import replay_surviving_hit

def test_surviving_hit(tmp_path: Path) -> None:
    replay_surviving_hit(tmp_path, os.environ["PILOT_REGISTERED"], os.environ["PILOT_UNREGISTERED"])
"""


def test_replay_fails_only_on_hit_remaining_after_redaction_and_writes_nothing(
    tmp_path: Path,
) -> None:
    registered, unregistered = secrets.token_urlsafe(32), _proof_value()
    home = tmp_path / "home"
    home.mkdir()
    with pytest.raises(ReplayMismatchError) as failure:
        replay_surviving_hit(home, registered, unregistered)
    message = str(failure.value)
    leaks = registered in message or unregistered in message
    assert not leaks, "the message leaks a value"
    for path in home.rglob("*"):
        if path.is_file():
            text = path.read_text(errors="replace")
            leaks = registered in text or unregistered in text
            assert not leaks, f"{path.name} leaks"
    module = tmp_path / "probe" / "test_probe.py"
    module.parent.mkdir()
    module.write_text(JUNIT_MODULE)
    junit = tmp_path / "junit.xml"
    env = {
        **os.environ,
        "PYTHONPATH": str(REPO_ROOT),
        "PILOT_REGISTERED": registered,
        "PILOT_UNREGISTERED": unregistered,
    }
    subprocess.run(
        [sys.executable, "-m", "pytest", str(module), "-q", "-p", "no:cacheprovider"]
        + ["--rootdir", str(module.parent), f"--junitxml={junit}"],
        cwd=REPO_ROOT,
        env=env,
        capture_output=True,
        timeout=300,
        check=False,
    )
    text = junit.read_text()
    assert "<failure" in text, "the replay in the junit run did not fail"
    leaks = registered in text or unregistered in text
    assert not leaks, "the junit text leaks a value"


def _hub_base_url() -> str:
    return (
        f"postgresql://{TEST_HUB_USER}:{HUB_PASSWORD}@127.0.0.1:{TEST_HUB_PORT}/{TEST_HUB_DBNAME}"
    )


def test_run_database_url_registered_whole_and_bare_password_url_refused() -> None:
    registry = SecretRegistry()
    run_url = _run_database_url()
    registry.register(run_url, "database_url")
    whole = [entry.value for entry in registry.entries()] == [run_url]
    assert whole, "the run database URL is not registered whole"
    other = f"postgresql://{TEST_HUB_USER}:{HUB_PASSWORD}@127.0.0.1:{TEST_HUB_PORT}/elsewhere"
    plain = (other, f"host=127.0.0.1 password={HUB_PASSWORD}", f"the {HUB_PASSWORD} role")
    base = _hub_base_url()
    percent = (f"%3A{HUB_PASSWORD}%40", f"%3a{HUB_PASSWORD}%40", f"%253A{HUB_PASSWORD}%2540")
    encoded = {
        *_base64_forms(HUB_PASSWORD),
        *_base64_forms(f"{TEST_HUB_USER}:{HUB_PASSWORD}"),
        *_base64_forms(base),
        *percent,
        quote(base, safe=""),
        f"password%3D{HUB_PASSWORD}",
    }
    built = set(pilot_scan.hub_password_forms())
    assert _base64_forms(HUB_PASSWORD) <= built, "the bare password's base64 forms are not built"
    assert _base64_forms(base) <= built, "the base hub URL's base64 forms are not built"
    for value in (*plain, *sorted(encoded)):
        for place, payload in _four_places(value).items():
            refused = _refused(payload, registry)
            shaped = pilot_scan.find_shapes(pilot_writer.serialize(payload))
            assert refused, f"a password form in a {place} is not refused"
            assert shaped, "the scan passes it"
    for passing in (RUN_DATABASE, f"{HUB_PASSWORD}_extra", *_base64_forms(RUN_DATABASE)):
        refused = _refused({"value": passing}, registry)
        assert not refused, "a longer identifier is refused"
    for directory in pilot_writer.TARGET_DIRS:
        for path in directory.rglob("*"):
            if path.suffix in {".json", ".sql", ".csv", ".yaml", ".md"}:
                text = path.read_text(errors="replace")
                assert not any(form in text for form in encoded), f"{path.name} holds a form"


def _calls(tree: ast.AST, name: str) -> set[str]:
    """The functions of a module whose bodies call ``name`` as a function or an attribute."""
    callers: set[str] = set()
    for node in ast.walk(tree):
        if not isinstance(node, ast.FunctionDef):
            continue
        for call in ast.walk(node):
            if isinstance(call, ast.Call):
                target = call.func
                called = target.attr if isinstance(target, ast.Attribute) else None
                if isinstance(target, ast.Name):
                    called = target.id
                if called == name:
                    callers.add(node.name)
    return callers


def test_recording_and_replay_call_one_pipeline() -> None:
    pipeline = "collect_redact_normalize"
    recorder = ast.parse((CONTRACTS / "recorder_v3.py").read_text())
    replay = ast.parse((CONTRACTS / "pilot_replay.py").read_text())
    assert _calls(recorder, pipeline), "the recorder's case path does not call the pipeline"
    assert "replay_case" in _calls(replay, pipeline), "replay_case does not call the pipeline"
    defined = {node.name for node in replay.body if isinstance(node, ast.FunctionDef)}
    assert pipeline in defined, "the pipeline function is not defined"
    for tree in (recorder, replay):
        assert _calls(tree, "redact") <= {pipeline}, "another function redacts a collected answer"
    normalizers = ("normalize_document", "normalize_images", "normalize_captures")
    for name in normalizers:
        assert _calls(replay, name) <= {pipeline}, f"another function calls {name}"
    for target in sorted(CONTRACTS.glob("test_pilot_replay_*.py")):
        text = target.read_text()
        tree = ast.parse(text)
        assert "replay_case" in {
            call.func.attr
            for call in ast.walk(tree)
            if isinstance(call, ast.Call) and isinstance(call.func, ast.Attribute)
        }, f"{target.name} does not replay through replay_case"
        assert "httpx" not in text and "recorder_v3." not in text, f"{target.name} sends itself"


def _log_record(second: int, function: str, message: str, trace: list[str]) -> str:
    head = f"2026-11-21 10:00:{second:02d} - {'WARNING':<8} - mcp.server.{function} - {message}\n"
    return head + "".join(f"{line}\n" for line in trace)


def _after_record(second: int, tool: str, sentinel: str, error: str) -> str:
    message = f"Workflow after_tool evaluation failed for {AFTER_SERVER}/{tool}: {sentinel}"
    trace = [
        "Traceback (most recent call last):",
        '  File "templating.py", line 313, in _render_template',
        f"    raise error  # {sentinel}",
        f"{error}: {sentinel} [0af1c2d3e4f5]",
    ]
    return _log_record(second, "apply_after_tool_workflow", message, trace)


def test_after_tool_raise_marker_reads_only_its_window_and_returns_no_log_text(
    tmp_path: Path,
) -> None:
    sentinel = f"sentinel-{secrets.token_hex(8)}"
    raised = "jinja2.exceptions.SecurityError"
    before = _after_record(0, AFTER_TOOL, sentinel, raised)
    before_pass = _log_record(
        1,
        "apply_before_tool_enforcement",
        f"Workflow evaluation failed for {AFTER_SERVER}/{AFTER_TOOL}: {sentinel}",
        [f"ValueError: {sentinel}"],
    )
    other_tool = _after_record(2, "echo", sentinel, "ValueError")
    matching = _after_record(3, AFTER_TOOL, sentinel, raised)
    after = _after_record(4, AFTER_TOOL, sentinel, raised)
    log = tmp_path / "mcp.log"
    log.write_text(before + before_pass + other_tool + matching + after)
    start = len(before.encode())
    end = start + len((before_pass + other_tool + matching).encode())
    marker = pilot_replay.after_tool_raise_marker(
        log, start, end, server=AFTER_SERVER, tool=AFTER_TOOL
    )
    assert marker == {"present": True, "exception_class": "SecurityError"}, (
        "the one matching record inside the window is not read as the marker"
    )
    quiet_end = start + len((before_pass + other_tool).encode())
    absent = pilot_replay.after_tool_raise_marker(
        log, start, quiet_end, server=AFTER_SERVER, tool=AFTER_TOOL
    )
    assert absent == {"present": False, "exception_class": None}, "a quiet window reads present"
    lines = [line for line in log.read_text().splitlines() if line]
    for window in ((0, end), (end, start)):
        with pytest.raises(MarkerWindowError) as failure:
            pilot_replay.after_tool_raise_marker(log, *window, server=AFTER_SERVER, tool=AFTER_TOOL)
        assert sentinel not in str(failure.value), "a raised message holds log text"
        assert not any(line in str(failure.value) for line in lines), "an error quotes a line"
    assert sentinel not in str(marker) and sentinel not in str(absent), "a marker holds log text"
    _check_collect_step(tmp_path / "home", sentinel, raised)


def _check_collect_step(home: Path, sentinel: str, raised: str) -> None:
    log = home / "logs" / pilot_replay.MCP_LOG_NAME
    log.parent.mkdir(parents=True)
    log.write_text(_after_record(0, AFTER_TOOL, sentinel, raised))
    events: list[str] = []
    reply = {"status": 200, "headers": {}, "body": {"isError": True, "text": "tool failed"}}

    def append_record() -> None:
        with log.open("a") as stream:
            stream.write(_after_record(5, AFTER_TOOL, sentinel, raised))

    def counting_size(path: Path) -> int:
        events.append("size")
        return path.stat().st_size if path.exists() else 0

    daemon = _FakeDaemon(home, SecretRegistry(), [reply, reply], events, append_record)
    named = _http_case("synthetic_after_pass_case", reply["body"])
    collected = pilot_replay.collect_redact_normalize(
        named, daemon=daemon, after_pass_observation=AFTER_BLOCK, log_size=counting_size
    )
    assert collected.tags == ("observed:after_tool_raised:SecurityError",), "no derived marker tag"
    assert sentinel not in str(collected), "the collected payload holds log text"
    assert events == ["size", "send", "size"], "the window is not taken around the request"
    events.clear()
    other = _http_case("synthetic_unnamed_case", reply["body"])
    pilot_replay.collect_redact_normalize(
        other, daemon=daemon, after_pass_observation=AFTER_BLOCK, log_size=counting_size
    )
    assert events == ["send"], "a case the block does not name reads the log"
