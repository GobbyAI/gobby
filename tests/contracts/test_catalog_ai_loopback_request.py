"""Request templates keep fake URL placeholders until the recorder sends them."""

from __future__ import annotations

import json
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import httpx
import pytest

from tests.contracts import corpus_v3, recorder_v3
from tests.contracts.http_corpus import CorpusError

FAMILY = "catalog_ai"
CASE = "catalog_ai_request_loopback_probe"
GROUP = "request_probe"
FAKE_BASE = "http://127.0.0.1:38051"
PLACEHOLDER = "@loopback:provider@"
MISSING = "@loopback:missing@"


def _case() -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": CASE,
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": "none",
        "group": GROUP,
        "ledger_key": "HTTP POST /api/synthetic",
        "request": {
            "method": "POST",
            "path": "/api/synthetic",
            "query": {"param": "plain-query"},
            "headers": {"x-synthetic": "plain-header"},
            "body": {"nested": ["plain-body", 7]},
        },
        "response": {"status": 200, "headers": {"content-type": "application/json"}, "body": {}},
        "mask": [],
    }


def _field_values(request: httpx.Request) -> tuple[str, str, str, Any]:
    return (
        request.url.path,
        request.url.params["param"],
        request.headers["x-synthetic"],
        json.loads(request.content),
    )


def _send(case: dict[str, Any], scratch: Path, received: list[httpx.Request]) -> None:
    def answer(request: httpx.Request) -> httpx.Response:
        received.append(request)
        return httpx.Response(200, json={})

    daemon = SimpleNamespace(loopback_fakes={"provider": SimpleNamespace(base_url=FAKE_BASE)})
    transport = httpx.MockTransport(answer)
    with httpx.Client(base_url="http://127.0.0.1:9", transport=transport) as client:
        recorder_v3._send("http", case, client, daemon, operator={}, scratch=scratch)


def test_send_expands_each_request_field_without_mutating_the_template(tmp_path: Path) -> None:
    case = _case()
    case["request"].update(
        path=f"/api/synthetic/{PLACEHOLDER}/path",
        query={"param": f"{PLACEHOLDER}/query"},
        headers={"x-synthetic": f"{PLACEHOLDER}/header"},
        body={"nested": [f"{PLACEHOLDER}/body", 7]},
    )
    original = json.dumps(case).encode()
    received: list[httpx.Request] = []
    _send(case, tmp_path, received)

    assert json.dumps(case).encode() == original
    assert _field_values(received[0]) == (
        f"/api/synthetic/{FAKE_BASE}/path",
        f"{FAKE_BASE}/query",
        f"{FAKE_BASE}/header",
        {"nested": [f"{FAKE_BASE}/body", 7]},
    )


def test_send_refuses_an_undeclared_fake_before_the_request(tmp_path: Path) -> None:
    case = _case()
    case["request"]["body"] = {"url": MISSING}
    received: list[httpx.Request] = []

    with pytest.raises(recorder_v3.RecorderError, match="missing"):
        _send(case, tmp_path, received)

    assert not received


def test_send_without_placeholders_preserves_the_request(tmp_path: Path) -> None:
    case = _case()
    original = json.dumps(case).encode()
    received: list[httpx.Request] = []
    _send(case, tmp_path, received)

    assert json.dumps(case).encode() == original
    assert _field_values(received[0]) == (
        "/api/synthetic",
        "plain-query",
        "plain-header",
        {"nested": ["plain-body", 7]},
    )


def _write_corpus(tmp_path: Path, placeholder: str) -> dict[str, Any]:
    case_file = f"{CASE}.json"
    case = _case()
    case["request"]["body"] = {"nested": [{"url": f"{placeholder}/v1"}]}
    manifest = {
        "schema_version": 3,
        "cases": [case_file],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
        "startup": {FAMILY: {"loopback_fakes": {"missing": {"replies": []}}}},
        "groups": {FAMILY: {GROUP: {"loopback_fakes": {"provider": {"replies": []}}}}},
    }
    (tmp_path / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
    (tmp_path / case_file).write_text(json.dumps(case), encoding="utf-8")
    return case


def test_loader_refuses_a_fake_absent_from_the_case_group(tmp_path: Path) -> None:
    _write_corpus(tmp_path, MISSING)

    with pytest.raises(CorpusError, match=rf"{CASE}.*missing"):
        corpus_v3.load_cases(tmp_path)


def test_loader_keeps_a_placeholder_for_a_fake_declared_by_the_group(tmp_path: Path) -> None:
    case = _write_corpus(tmp_path, PLACEHOLDER)

    assert corpus_v3.load_cases(tmp_path) == [case]
