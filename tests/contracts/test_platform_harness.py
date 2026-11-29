"""The platform families' harness extensions.

The platform families answer what the pilot's harness cannot record: API-key plaintext, session
cookies, redirect and file headers, binary bodies, multipart and raw request bodies, REST tool
refusals, and users other than the machine owner. Each extension is opt-in, so every case without
it records the same bytes as before. Every secret here is generated at run time, and each check
that touches one is computed before its assert, so a failure prints no generated value.
"""

from __future__ import annotations

import base64
import copy
import hashlib
import hmac
import json
import secrets
import uuid
from collections.abc import Iterator, Mapping
from contextlib import contextmanager
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

import httpx
import pytest

from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts import (
    corpus_v3,
    http_corpus,
    pilot_policy,
    pilot_replay,
    pilot_send,
    pilot_signing,
    pilot_writer,
    recorder_v3,
    recorder_v3_seeds,
)
from tests.contracts.http_corpus import CorpusError
from tests.contracts.platform_secret_fields import platform_response_secret_fields
from tests.contracts.recorder_daemon_v3 import _apply_schema
from tests.contracts.recorder_v3_redact import SecretRegistry, placeholder
from tests.contracts.recorder_v3_seeds import PILOT_NS, SeededCase, SeedError
from tests.contracts.recorder_v3_support import RecorderError, send_mcp_rest

pytestmark = pytest.mark.unit

FAMILY = "platform_probe"
ORIGIN = "http://127.0.0.1:1"
COOKIE_NAME = "gobby_session"
POLICY = pilot_policy.load_policy()
# A route no family policy lists, so the probe block it joins never duplicates a family pair.
PROBE_ROUTE = "/api/platform-probe/body"
PLATFORM_HEADERS = (
    "location",
    "referrer-policy",
    "content-disposition",
    "etag",
    "accept-ranges",
    "content-range",
    "content-length",
)


@dataclass
class _FakeDaemon:
    """A group daemon stand-in that answers each send from a list."""

    run_home: Path
    registry: SecretRegistry
    answers: list[Any] = field(default_factory=list)

    def send(self, case: Mapping[str, Any]) -> Any:
        return self.answers.pop(0)


def _request(method: str, path: str, **extra: Any) -> dict[str, Any]:
    return {"method": method, "path": path, "query": {}, "headers": {}, "body": None, **extra}


def _pipeline_case(name: str, method: str, path: str, **extra: Any) -> dict[str, Any]:
    return {
        "name": name,
        "kind": "http",
        "credential": "operator",
        "request": _request(method, path),
        **extra,
        "mask": [],
    }


def _collect(case: Mapping[str, Any], raw: Any, home: Path) -> tuple[Any, SecretRegistry]:
    """Run one raw answer through the pipeline with the platform's response secret fields."""
    registry = SecretRegistry()
    daemon = _FakeDaemon(run_home=home, registry=registry, answers=[raw])
    collected = pilot_replay.collect_redact_normalize(
        case,
        daemon=daemon,
        after_pass_observation=None,
        response_secret_fields=platform_response_secret_fields(POLICY),
    )
    return collected.response, registry


@pytest.mark.parametrize("path", ["/api/auth/keys", "/api/auth/keys/bootstrap"])
def test_platform_fields_redact_the_key_plaintext_an_api_key_route_answers(
    tmp_path: Path, path: str
) -> None:
    key = "gobby_" + secrets.token_hex(24)
    case = _pipeline_case("platform_probe_key", "POST", path)
    raw = {
        "status": 200,
        "headers": {"content-type": "application/json"},
        "body": {"id": "k-1", "name": "probe", "key": key},
    }
    response, registry = _collect(case, raw, tmp_path)
    placed = response["body"]["key"] == placeholder("api_key")
    survives = key in json.dumps(response)
    assert placed, "the key plaintext an API-key route answers is not its placeholder"
    assert not survives, "the key plaintext survives the pipeline"
    refused = pilot_writer.refusals(tmp_path / "case.json", response, registry=registry)
    assert refused == [], f"the writer refuses the redacted answer: {refused}"


SIGNED_IN = [
    ("POST", "/api/auth/login", 200, "HttpOnly; Path=/; SameSite=lax"),
    ("GET", "/api/auth/sign-in", 303, "HttpOnly; Max-Age=604800; Path=/; SameSite=strict"),
]


@pytest.mark.parametrize(("method", "path", "status", "attributes"), SIGNED_IN)
def test_platform_case_records_a_redacted_session_cookie_object(
    tmp_path: Path, method: str, path: str, status: int, attributes: str
) -> None:
    cookie = secrets.token_hex(32)
    case = _pipeline_case("platform_probe_cookie", method, path, platform_http=True)
    answer = httpx.Response(
        status,
        headers=[("set-cookie", f"{COOKIE_NAME}={cookie}; {attributes}")],
        json={"ok": True, "echo": cookie},
    )
    raw = http_corpus.normalize_response({**case, "mask": []}, answer)
    response, registry = _collect(case, raw, tmp_path)
    expected = {
        "name": COOKIE_NAME,
        "value": placeholder("session_cookie"),
        "attributes": attributes.split("; "),
    }
    derived = response.get("session_cookie") == expected
    assert derived, "the session cookie is not recorded as its redacted object"
    survives = cookie in json.dumps(response)
    assert not survives, "the session cookie value survives the pipeline"
    named = {name.lower() for name in response["headers"]}
    assert "set-cookie" not in named, "a Set-Cookie header is recorded"
    refused = pilot_writer.refusals(tmp_path / "case.json", response, registry=registry)
    assert refused == [], f"the writer refuses the redacted answer: {refused}"


def test_platform_case_records_a_logout_cookie_as_an_empty_value() -> None:
    attributes = ["expires=Tue, 24 Nov 2026 18:05:25 GMT", "Max-Age=0", "Path=/", "SameSite=lax"]
    header = f'{COOKIE_NAME}=""; ' + "; ".join(attributes)
    answer = httpx.Response(200, headers=[("set-cookie", header)], json={"ok": True})
    recorded = http_corpus.normalize_response({"mask": [], "platform_http": True}, answer)
    expected = {"name": COOKIE_NAME, "value": "", "attributes": attributes}
    assert recorded.get("session_cookie") == expected, "a cleared cookie is not an empty value"


def test_platform_case_keeps_the_extra_response_headers_and_a_default_case_is_unchanged() -> None:
    headers = {
        "content-type": "text/plain; charset=utf-8",
        "location": "/login?next=%2F",
        "referrer-policy": "no-referrer",
        "content-disposition": 'attachment; filename="note.txt"',
        "etag": '"probe-1"',
        "accept-ranges": "bytes",
        "content-range": "bytes 0-4/10",
        "content-length": "5",
        "x-probe-other": "dropped",
    }
    answer = httpx.Response(206, headers=headers, content=b"01234")
    recorded = http_corpus.normalize_response({"mask": [], "platform_http": True}, answer)
    kept = list(recorded["headers"])
    assert kept == ["content-type", *PLATFORM_HEADERS], f"an opted-in case keeps {kept}"
    assert recorded["headers"]["location"] == "/login?next=%2F"
    default = http_corpus.normalize_response({"mask": []}, answer)
    assert default["headers"] == {"content-type": "text/plain; charset=utf-8"}, (
        "a case without the key records other headers than before"
    )


def test_platform_case_records_a_binary_body_as_base64_and_text_as_text() -> None:
    image = b"\x89PNG\r\n\x1a\n" + bytes(range(256))
    answer = httpx.Response(200, headers={"content-type": "image/png"}, content=image)
    recorded = http_corpus.normalize_response({"mask": [], "platform_http": True}, answer)
    encoded = base64.b64encode(image).decode()
    assert recorded["body"] == {"base64": encoded}, "a binary body is not recorded as base64"
    markdown = httpx.Response(200, headers={"content-type": "text/markdown"}, content=b"# Notes\n")
    text = http_corpus.normalize_response({"mask": [], "platform_http": True}, markdown)
    assert text["body"] == "# Notes\n", "a text body is not recorded as its text"
    default = http_corpus.normalize_response({"mask": []}, answer)
    assert default["body"] == answer.text, "a case without the key records another body"


def _probe_policy() -> dict[str, Any]:
    """The pilot policy with one synthetic block that lists the probe route."""
    policy = copy.deepcopy(POLICY)
    policy["routes"]["platform_probe"] = [{"method": "POST", "route": PROBE_ROUTE}]
    return policy


def _wire(
    case: Mapping[str, Any],
    root: Path,
    *,
    keys: Mapping[str, pilot_signing.SignerKey] | None = None,
    families: Mapping[str, Mapping[str, Any]] | None = None,
) -> tuple[list[httpx.Request], str | None]:
    """Send an http case through the recorder's sender and the policy transport, signing with
    ``keys`` when given, as a recording run's pool does. ``families`` replaces the family files
    on disk.

    Returns every request the policy admitted, with its body read, and the refusal, if any.
    """
    sent: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        request.read()
        sent.append(request)
        return httpx.Response(200, json={"ok": True})

    pool = pilot_send.ClientPool(
        ORIGIN,
        run_root=root,
        transport=httpx.MockTransport(answer),
        policy=_probe_policy(),
        families=families,
        keys=keys,
    )
    try:
        recorder_v3._send("http", case, pool.client(case), None, operator={}, scratch=root)
    except pilot_policy.SendRefusedError as error:
        return sent, str(error)
    finally:
        pool.close()
    return sent, None


MULTIPART = [
    {
        "name": "file",
        "filename": "note.txt",
        "content_type": "text/plain",
        "content_base64": base64.b64encode(b"hello probe").decode(),
    },
    {"name": "purpose", "value": "chat"},
]


def _body_case(name: str, path: str = PROBE_ROUTE, **body: Any) -> dict[str, Any]:
    return {
        "name": name,
        "kind": "http",
        "credential": "none",
        "request": _request("POST", path, **body),
        "mask": [],
    }


def test_a_multipart_request_body_reaches_the_wire_through_the_policy(tmp_path: Path) -> None:
    sent, refusal = _wire(_body_case("platform_probe_multipart", multipart=MULTIPART), tmp_path)
    assert refusal is None, f"the policy refuses a declared multipart body: {refusal}"
    content_type = sent[-1].headers.get("content-type", "")
    assert content_type.startswith("multipart/form-data; boundary="), (
        f"the request is sent as {content_type!r}, not multipart"
    )
    body = sent[-1].content
    assert b'name="file"; filename="note.txt"' in body, "the file part is not sent"
    assert b"hello probe" in body, "the file part's bytes are not sent"
    assert b'name="purpose"' in body and b"chat" in body, "the form field is not sent"
    stray = _body_case("platform_probe_stray", "/api/probe/unlisted", multipart=MULTIPART)
    _, unlisted = _wire(stray, tmp_path)
    assert unlisted is not None, "a multipart body passes a route the inventory does not list"


def test_a_multipart_body_reaches_the_wire_through_a_pool_holding_the_run_keys(
    tmp_path: Path,
) -> None:
    keys, _daemon_half = pilot_signing.run_signers()
    assert keys, "no committed family declares a signed header, so the run holds no keys"
    case = _body_case("platform_probe_multipart", multipart=MULTIPART)
    sent, refusal = _wire(case, tmp_path, keys=keys)
    assert refusal is None, f"a keyed pool refuses a declared multipart body: {refusal}"
    assert len(sent) == 1, f"{len(sent)} requests reached the wire"
    body = sent[0].content
    assert b'name="file"; filename="note.txt"' in body, "the file part is not sent"
    assert b"hello probe" in body, "the file part's bytes are not sent"
    assert b'name="purpose"' in body and b"chat" in body, "the form field is not sent"


def test_a_signed_header_on_a_multipart_route_signs_the_bytes_on_the_wire(tmp_path: Path) -> None:
    # No committed signed family sends multipart, so a synthetic family signs the probe route.
    declaration = {
        "route": f"POST {PROBE_ROUTE}",
        "header": "X-Probe-Signature",
        "timestamp_header": "X-Probe-Timestamp",
        "kind": "hmac_sha256",
        "signs": "v0:{timestamp}:{body}",
        "value": "v0={signature}",
        "encoding": "hex",
        "secret": "probe_signing_secret",
    }
    families = {
        "platform_probe": {"family": "platform_probe", "signed_headers": {"probe": declaration}}
    }
    keys = pilot_signing.generate_keys({"probe": declaration})
    case = {
        **_body_case("platform_probe_multipart", multipart=MULTIPART),
        "family": "platform_probe",
    }
    sent, refusal = _wire(case, tmp_path, keys=keys, families=families)
    assert refusal is None and len(sent) == 1, f"the signed multipart send is refused: {refusal}"
    request = sent[0]
    body = request.content
    stamp = request.headers.get("X-Probe-Timestamp", "")
    expected = hmac.new(keys["probe"].signing, f"v0:{stamp}:".encode() + body, hashlib.sha256)
    assert b"hello probe" in body, "the multipart file part is not on the wire"
    assert request.headers.get("X-Probe-Signature") == f"v0={expected.hexdigest()}", (
        "the signature does not verify over the multipart bytes the daemon receives"
    )


def test_a_raw_request_body_reaches_the_wire_through_the_policy(tmp_path: Path) -> None:
    data = bytes(range(64))
    content = {
        "content_type": "application/octet-stream",
        "base64": base64.b64encode(data).decode(),
    }
    sent, refusal = _wire(_body_case("platform_probe_raw", content=content), tmp_path)
    assert refusal is None, f"the policy refuses a declared raw body: {refusal}"
    assert sent[-1].headers.get("content-type") == "application/octet-stream"
    assert sent[-1].content == data, "the raw body's bytes are not sent as declared"


@pytest.mark.parametrize(
    "path", ["/api/mcp/tools/call", "/api/mcp/gobby-probe/tools/probe", "/mcp"]
)
def test_a_declared_body_on_a_tool_route_is_refused_before_the_policy(
    tmp_path: Path, path: str
) -> None:
    # A tool route's body names the tool call the policy checks, so it must stay JSON.
    case = _body_case("platform_probe_tool", path, content=RAW_CONTENT)
    sent, refusal = _wire(case, tmp_path)
    assert sent == [], "a request reached the wire"
    assert refusal is not None and "takes a JSON body only" in refusal, (
        f"a declared body on {path} is not refused as JSON-only: {refusal}"
    )


def test_a_wire_body_other_than_its_declaration_is_refused() -> None:
    case = _body_case("platform_probe_raw", content=RAW_CONTENT)
    wire = httpx.Request(
        "POST",
        f"{ORIGIN}{PROBE_ROUTE}",
        headers={"content-type": "application/octet-stream"},
        content=b"other bytes",
    )
    with pytest.raises(pilot_policy.SendRefusedError, match="differs from its declared content"):
        pilot_send.declared_body_view(wire, case=case, origin=ORIGIN)
    plain = _body_case("platform_probe_plain")
    assert pilot_send.declared_body_view(wire, case=plain, origin=ORIGIN) is wire, (
        "a case without a declared body form is not checked as it is"
    )


def test_an_unlisted_route_that_sets_a_session_cookie_is_refused(tmp_path: Path) -> None:
    cookie = secrets.token_hex(32)
    case = _pipeline_case("platform_probe_unlisted", "POST", "/api/auth/logout", platform_http=True)
    answer = httpx.Response(
        200, headers=[("set-cookie", f"{COOKIE_NAME}={cookie}; Path=/")], json={"ok": True}
    )
    raw = http_corpus.normalize_response({**case, "mask": []}, answer)
    with pytest.raises(RecorderError, match="session cookie value is not redacted"):
        _collect(case, raw, tmp_path)


def _rest(invocation: Mapping[str, Any], status: int) -> tuple[Any, str | None]:
    """Call ``send_mcp_rest`` against an answer of ``status``; return its body or refusal."""

    def answer(request: httpx.Request) -> httpx.Response:
        return httpx.Response(status, json={"detail": "probe"})

    with httpx.Client(base_url=ORIGIN, transport=httpx.MockTransport(answer)) as client:
        try:
            return send_mcp_rest(client, invocation, operator={}), None
        except RecorderError as error:
            return None, str(error)


REST_INVOCATION = {"transport": "rest", "server": "gobby-probe", "tool": "probe", "arguments": {}}


def test_a_rest_tool_answer_with_its_expected_status_is_recorded() -> None:
    body, refusal = _rest({**REST_INVOCATION, "expected_status": 404}, 404)
    assert refusal is None, f"an answer with the declared expected status is refused: {refusal}"
    assert body == {"detail": "probe"}, "the refusal body is not the recording"


def test_a_rest_tool_answer_other_than_its_expected_status_is_refused() -> None:
    body, refusal = _rest({**REST_INVOCATION, "expected_status": 404}, 200)
    assert refusal is not None, "an answer other than the declared expected status is recorded"
    assert body is None


def _jar_probe(tmp_path: Path, **extra: Any) -> tuple[int, str | None, str | None]:
    """Send two requests on one pool client whose answers set a cookie.

    Returns how many cookies the client's jar keeps after the first answer, the cookie header
    the second request carries when it is sent, and the send policy's refusal when it is not.
    """
    sent: list[httpx.Request] = []
    cookie = secrets.token_hex(32)

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(request)
        return httpx.Response(
            200, headers=[("set-cookie", f"{COOKIE_NAME}={cookie}; Path=/")], json={}
        )

    case = {
        "name": "platform_probe_jar",
        "kind": "http",
        "credential": "none",
        "request": _request("GET", "/api/auth/status"),
        **extra,
    }
    pool = pilot_send.ClientPool(ORIGIN, run_root=tmp_path, transport=httpx.MockTransport(answer))
    refusal: str | None = None
    try:
        client = pool.client(case)
        client.get("/api/auth/status")
        kept = len(client.cookies.jar)
        try:
            client.get("/api/auth/status")
        except pilot_policy.SendRefusedError as error:
            refusal = str(error)
    finally:
        pool.close()
    sent_cookie = sent[-1].headers.get("cookie") if refusal is None else None
    return kept, sent_cookie, refusal


def test_a_platform_case_client_keeps_no_cookie_a_response_sets(tmp_path: Path) -> None:
    kept, sent_cookie, refusal = _jar_probe(tmp_path, platform_http=True)
    assert kept == 0, f"the platform client's jar keeps {kept} cookie(s) a response set"
    assert refusal is None, f"a later platform request is refused: {refusal}"
    assert sent_cookie is None, "a later platform request carries a jar cookie"


def test_a_default_case_client_keeps_the_cookie_and_the_policy_refuses_it(
    tmp_path: Path,
) -> None:
    kept, sent_cookie, refusal = _jar_probe(tmp_path)
    assert kept == 1, f"a default client's jar keeps {kept} cookie(s), not the one set"
    assert sent_cookie is None, "a default client sent an undeclared jar cookie"
    assert refusal is not None, "the send policy let an undeclared jar cookie through"
    assert "cookie" in refusal, f"the refusal names something else: {refusal}"


def _corpus_case(name: str, **extra: Any) -> dict[str, Any]:
    """A valid http case on the probe route; ``extra`` keys go between ``response`` and ``mask``."""
    request = extra.pop("request", _request("POST", PROBE_ROUTE))
    return {
        "schema_version": 3,
        "name": name,
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": "none",
        "ledger_key": f"HTTP POST {PROBE_ROUTE}",
        "request": request,
        "response": {"status": 200, "headers": {"content-type": "application/json"}, "body": {}},
        **extra,
        "mask": [],
    }


def _rest_case(name: str, invocation: Mapping[str, Any]) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": name,
        "kind": "mcp",
        "family": FAMILY,
        "backend": "up",
        "credential": "operator",
        "ledger_key": f"MCP {invocation['server']}:{invocation['tool']}",
        "invocation": dict(invocation),
        "response": {"detail": "probe"},
        "mask": [],
    }


def _load_refusal(root: Path, cases: list[dict[str, Any]]) -> str | None:
    """Write a corpus of ``cases`` and load it; return the loader's refusal, or None."""
    root.mkdir(parents=True, exist_ok=True)
    for case in cases:
        (root / f"{case['name']}.json").write_text(json.dumps(case))
    manifest = {
        "schema_version": 3,
        "cases": [f"{case['name']}.json" for case in cases],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
    }
    (root / "manifest.json").write_text(json.dumps(manifest))
    try:
        corpus_v3.load_cases(root)
    except CorpusError as error:
        return str(error)
    return None


RAW_CONTENT = {"content_type": "application/octet-stream", "base64": "AAEC"}


def test_the_loader_accepts_the_platform_case_keys(tmp_path: Path) -> None:
    cases = [
        _corpus_case(
            "platform_probe_multipart",
            request=_request("POST", PROBE_ROUTE, multipart=MULTIPART),
            platform_http=True,
        ),
        _corpus_case(
            "platform_probe_raw", request=_request("POST", PROBE_ROUTE, content=RAW_CONTENT)
        ),
        _rest_case("platform_probe_rest", {**REST_INVOCATION, "expected_status": 404}),
    ]
    refusal = _load_refusal(tmp_path / "corpus", cases)
    assert refusal is None, f"the loader refuses a platform case key: {refusal}"


MALFORMED = {
    "multipart_with_body": _corpus_case(
        "platform_probe_bad", request=_request("POST", PROBE_ROUTE, multipart=MULTIPART, body={})
    ),
    "multipart_and_content": _corpus_case(
        "platform_probe_bad",
        request=_request("POST", PROBE_ROUTE, multipart=MULTIPART, content=RAW_CONTENT),
    ),
    "part_without_name": _corpus_case(
        "platform_probe_bad", request=_request("POST", PROBE_ROUTE, multipart=[{"value": "x"}])
    ),
    "part_with_value_and_content_base64": _corpus_case(
        "platform_probe_bad",
        request=_request(
            "POST", PROBE_ROUTE, multipart=[{"name": "f", "value": "x", "content_base64": ""}]
        ),
    ),
    "content_without_base64": _corpus_case(
        "platform_probe_bad",
        request=_request("POST", PROBE_ROUTE, content={"content_type": "text/plain"}),
    ),
    "content_base64_malformed": _corpus_case(
        "platform_probe_bad",
        request=_request("POST", PROBE_ROUTE, content={**RAW_CONTENT, "base64": "not base64!!"}),
    ),
    "part_base64_malformed": _corpus_case(
        "platform_probe_bad",
        request=_request(
            "POST",
            PROBE_ROUTE,
            multipart=[
                {
                    "name": "f",
                    "filename": "probe.bin",
                    "content_type": "application/octet-stream",
                    "content_base64": "not base64!!",
                }
            ],
        ),
    ),
    "expected_status_off_rest": _rest_case(
        "platform_probe_bad", {**REST_INVOCATION, "transport": "http", "expected_status": 404}
    ),
    "expected_status_not_an_int": _rest_case(
        "platform_probe_bad", {**REST_INVOCATION, "expected_status": "404"}
    ),
}


@pytest.mark.parametrize("form", list(MALFORMED))
def test_the_loader_refuses_a_malformed_platform_case_key(tmp_path: Path, form: str) -> None:
    case = MALFORMED[form]
    if form == "expected_status_off_rest":
        # An http-transport answer is the JSON-RPC message, so only expected_status is wrong.
        rpc = {"jsonrpc": "2.0", "id": 2, "result": {}}
        case = {**case, "response": rpc, "mask": []}
    refusal = _load_refusal(tmp_path / "corpus", [case])
    assert refusal is not None, f"the loader accepts {form}"


def test_the_loader_takes_platform_http_only_as_true_on_an_http_case(tmp_path: Path) -> None:
    accepted = _load_refusal(
        tmp_path / "ok", [_corpus_case("platform_probe_ok", platform_http=True)]
    )
    assert accepted is None, f"the loader refuses platform_http true: {accepted}"
    false = _load_refusal(tmp_path / "f", [_corpus_case("platform_probe_f", platform_http=False)])
    assert false is not None, "the loader accepts platform_http false"
    rest = {**_rest_case("platform_probe_m", REST_INVOCATION), "platform_http": True}
    rest["mask"] = rest.pop("mask")
    assert _load_refusal(tmp_path / "m", [rest]) is not None, "an mcp case takes platform_http"


PROBE_BYTES = b"hello probe"
# A field part and a file part in the request part shapes every corpus case shares.
SHARED_PARTS = [
    {"name": "purpose", "value": "chat"},
    {
        "name": "file",
        "filename": "note.txt",
        "content_type": "text/plain",
        "content_base64": base64.b64encode(PROBE_BYTES).decode(),
    },
]
_FILE_PART = SHARED_PARTS[1]
# Parts that are neither exactly a field nor exactly a file of the shared shapes.
OFF_SHAPE_PARTS = {
    "a field with an empty name": {"name": "", "value": "chat"},
    "a field with a filename": {"name": "purpose", "filename": "note.txt", "value": "chat"},
    "a file without its content type": {
        key: value for key, value in _FILE_PART.items() if key != "content_type"
    },
    "a file with an empty filename": {**_FILE_PART, "filename": ""},
    "a file whose bytes are not base64": {**_FILE_PART, "content_base64": "not base64!"},
    "a part with an unknown key": {**SHARED_PARTS[0], "extra": "x"},
}
# The text and base64 part forms the shared shapes replace.
TEXT_FORM_PARTS = {
    "a field as text": {"name": "purpose", "text": "chat"},
    "a file as text": {
        "name": "file",
        "filename": "note.txt",
        "content_type": "text/plain",
        "text": "hello probe",
    },
    "a file as base64": {
        "name": "file",
        "filename": "note.txt",
        "content_type": "text/plain",
        "base64": base64.b64encode(PROBE_BYTES).decode(),
    },
    "a file as text without a content type": {
        "name": "file",
        "filename": "note.txt",
        "text": "hello probe",
    },
}


def _parts_case(name: str, parts: list[dict[str, str]]) -> dict[str, Any]:
    request = _request("POST", PROBE_ROUTE, multipart=parts)
    return _corpus_case(name, request=request, platform_http=True)


def test_a_platform_case_takes_the_shared_field_and_file_part_shapes(tmp_path: Path) -> None:
    accepted = _load_refusal(
        tmp_path / "shared", [_parts_case("platform_probe_parts", SHARED_PARTS)]
    )
    assert accepted is None, f"the loader refuses the shared part shapes: {accepted}"
    refusals = {
        what: _load_refusal(tmp_path / f"off-{index}", [_parts_case("platform_probe_bad", [part])])
        for index, (what, part) in enumerate(OFF_SHAPE_PARTS.items())
    }
    loaded = sorted(
        what for what, refusal in refusals.items() if refusal is None or "multipart" not in refusal
    )
    assert loaded == [], f"the loader takes parts off the shared shapes: {loaded}"


@pytest.mark.parametrize("form", list(TEXT_FORM_PARTS))
def test_a_platform_case_refuses_the_text_and_base64_part_forms(tmp_path: Path, form: str) -> None:
    case = _parts_case("platform_probe_bad", [TEXT_FORM_PARTS[form]])
    refusal = _load_refusal(tmp_path / "corpus", [case])
    assert refusal is not None and "multipart" in refusal, f"the loader accepts {form}: {refusal}"


def test_shared_shape_parts_are_sent_as_form_fields_and_files() -> None:
    request = _request("POST", PROBE_ROUTE, multipart=SHARED_PARTS)
    arguments = http_corpus.request_body_arguments(request)
    expected = {
        "files": [
            ("purpose", (None, b"chat", None)),
            ("file", ("note.txt", PROBE_BYTES, "text/plain")),
        ]
    }
    assert arguments == expected, f"the shared parts are sent as {arguments}"


@contextmanager
def _migrated(tmp_path: Path) -> Iterator[tuple[PostgresHubDatabase, str]]:
    """A per-run database on the isolated hub with the checkout's schema; yields its run token."""
    home = tmp_path / "schema-home"
    home.mkdir(parents=True, exist_ok=True)
    with recorder_v3.open_run_database() as run:
        _apply_schema(run.url, home)
        database = PostgresHubDatabase(run.url)
        try:
            yield database, run.name.rsplit("_", 1)[1][:8]
        finally:
            database.close()


def _seeded(
    case: Mapping[str, Any], database: PostgresHubDatabase, root: Path, token: str
) -> tuple[SeededCase | None, str | None]:
    try:
        seeded = recorder_v3_seeds.apply_case_seeds(
            case, database=database, run_root=root, run_token=token
        )
    except SeedError as error:
        return None, str(error)
    return seeded, None


@pytest.mark.integration
def test_a_user_principal_seed_writes_a_second_user_with_a_fixed_id(tmp_path: Path) -> None:
    name, label = "platform_probe_user", "other"
    expected = str(uuid.uuid5(PILOT_NS, f"{name}/{label}"))
    case = {"name": name, "seed": [{"principal": {"label": label, "kind": "user"}}]}
    with _migrated(tmp_path) as (database, token):
        seeded, refusal = _seeded(case, database, tmp_path / "run", token)
        assert refusal is None, f"a user principal seed is refused: {refusal}"
        assert seeded is not None
        resolved = recorder_v3_seeds.resolve_placeholders(
            {"user": f"@user_id:{label}@"}, seeded=seeded, case_name=name
        )
        assert resolved == {"user": expected}, "the user id is not fixed by case and label"
        with database.transaction() as connection:
            rows = connection.execute("SELECT id, password_hash FROM users ORDER BY id").fetchall()
    ids = {str(row["id"]) for row in rows}
    assert expected in ids, "the second user's row is not written"
    assert len(ids) == 2, f"the run holds {len(ids)} users, not the owner and the second user"
    hashed = all(row["password_hash"] for row in rows if str(row["id"]) == expected)
    assert hashed, "the second user has no password hash"
