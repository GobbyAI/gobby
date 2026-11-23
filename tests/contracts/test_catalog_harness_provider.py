"""The loopback provider fake and its request log as a ``provider_loopback`` case side effect."""

from __future__ import annotations

import json
import socket
from collections.abc import Callable
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import corpus_v3
from tests.contracts.catalog.fakes.provider_http import (
    LOOPBACK_HOST,
    UNSCRIPTED_BODY,
    LoopbackProvider,
    PortBusyError,
    ProviderLoopbackCapture,
    ScriptedReply,
)
from tests.contracts.http_corpus import CorpusError

pytestmark = pytest.mark.unit

CHAT = "/v1/chat/completions"
REPLIES = (
    ScriptedReply("POST", CHAT, status=503, body={"error": {"message": "synthetic overload"}}),
    ScriptedReply("POST", CHAT, body={"id": "synthetic-1", "choices": []}),
)


def _client() -> httpx.Client:
    return httpx.Client(trust_env=False, timeout=10.0)


def _listening(fake: LoopbackProvider) -> None:
    assert fake.port != 0, f"the {fake.name} fake is not listening"
    assert fake.host == LOOPBACK_HOST, f"the {fake.name} fake is bound to {fake.host}"
    assert fake.base_url == f"http://{LOOPBACK_HOST}:{fake.port}", "the base URL is not loopback"


def _logged(entries: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [{key: value for key, value in entry.items() if key != "arrival"} for entry in entries]


def test_the_fake_answers_a_route_script_in_order_and_logs_every_request() -> None:
    with LoopbackProvider("synthetic_llm", REPLIES) as fake, _client() as client:
        _listening(fake)
        statuses = [
            client.post(f"{fake.base_url}{CHAT}", json={"model": "synthetic", "turn": n})
            for n in range(3)
        ]
        unscripted = client.get(f"{fake.base_url}/v1/models", params={"limit": "2"})
        entries = fake.requests()
    assert [answer.status_code for answer in statuses] == [503, 200, 200], "script order differs"
    assert statuses[2].json() == {"id": "synthetic-1", "choices": []}, "the last reply repeats"
    assert unscripted.status_code == 404, "an unscripted route is not 404"
    assert unscripted.json() == UNSCRIPTED_BODY, "the unscripted body differs"
    arrivals = [entry["arrival"] for entry in entries]
    assert arrivals == sorted(arrivals) and len(set(arrivals)) == 4, f"arrivals: {arrivals}"
    posted = {"method": "POST", "path": CHAT, "query": {}, "content_type": "application/json"}
    assert _logged(entries) == [
        *({**posted, "body": {"model": "synthetic", "turn": n}} for n in range(3)),
        {
            "method": "GET",
            "path": "/v1/models",
            "query": {"limit": "2"},
            "content_type": None,
            "body": None,
        },
    ], f"the request log differs: {entries}"


def _refusal(call: Callable[[], object]) -> str | None:
    try:
        call()
    except PortBusyError as error:
        return str(error)
    return None


def test_a_busy_fixed_port_is_refused_and_a_free_one_is_bound() -> None:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as held:
        held.bind((LOOPBACK_HOST, 0))
        held.listen(1)
        busy = held.getsockname()[1]
        fake = LoopbackProvider("synthetic_busy", REPLIES, port=busy)
        refusal = _refusal(fake.start)
        fake.stop()
    assert refusal is not None, f"the fake bound the busy port {busy}"
    assert str(busy) in refusal, f"the refusal does not name the port: {refusal}"
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind((LOOPBACK_HOST, 0))
        free = probe.getsockname()[1]
    with LoopbackProvider("synthetic_free", REPLIES, port=free) as fake:
        assert fake.port == free, f"the fake took {fake.port}, not the free fixed port {free}"


def test_the_capture_is_the_listed_fakes_requests_of_the_case_in_arrival_order() -> None:
    first = LoopbackProvider("synthetic_first", REPLIES)
    second = LoopbackProvider("synthetic_second", (ScriptedReply("GET", "/api/tags"),))
    other = LoopbackProvider("synthetic_other", (ScriptedReply("GET", "/health"),))
    fakes = {fake.name: fake for fake in (first, second, other)}
    with first, second, other, _client() as client:
        for fake in fakes.values():
            _listening(fake)
        client.post(f"{first.base_url}{CHAT}", json={"before": "the case"})
        with ProviderLoopbackCapture(fakes, ["synthetic_first", "synthetic_second"]) as capture:
            client.get(f"{second.base_url}/api/tags")
            client.get(f"{other.base_url}/health")
            client.post(f"{first.base_url}{CHAT}", json={"model": "synthetic"})
            drained = capture.drain()
    assert drained == [
        {
            "fake": "synthetic_second",
            "method": "GET",
            "path": "/api/tags",
            "query": {},
            "content_type": None,
            "body": None,
        },
        {
            "fake": "synthetic_first",
            "method": "POST",
            "path": CHAT,
            "query": {},
            "content_type": "application/json",
            "body": {"model": "synthetic"},
        },
    ], f"the capture differs from the case's listed requests: {drained}"


def _corpus(root: Path, effect: dict[str, Any]) -> Path:
    case = {
        "schema_version": 3,
        "name": "synthetic_loopback",
        "kind": "http",
        "family": "synthetic",
        "backend": "up",
        "credential": "none",
        "ledger_key": "HTTP GET /api/synthetic",
        "request": {
            "method": "GET",
            "path": "/api/synthetic",
            "query": {},
            "headers": {},
            "body": None,
        },
        "response": {"status": 200, "headers": {}, "body": None},
        "side_effects": [effect],
        "mask": [],
    }
    manifest = {
        "schema_version": 3,
        "cases": ["synthetic_loopback.json"],
        "families": {"synthetic": {"parity": "proxy", "origin": "python"}},
    }
    root.mkdir(parents=True)
    (root / "manifest.json").write_text(json.dumps(manifest))
    (root / "synthetic_loopback.json").write_text(json.dumps(case))
    return root


def _load_refusal(root: Path) -> str | None:
    try:
        corpus_v3.load_cases(root)
    except CorpusError as error:
        return str(error)
    return None


def test_the_loader_accepts_a_provider_loopback_effect_that_lists_its_fakes(
    tmp_path: Path,
) -> None:
    listed = {"channel": "provider_loopback", "match": {"fakes": ["synthetic_llm"]}}
    accepted = _load_refusal(_corpus(tmp_path / "listed", listed))
    assert accepted is None, f"the loader refused a provider_loopback effect: {accepted}"
    for what, match in {
        "no fakes": {},
        "an empty list": {"fakes": []},
        "a blank name": {"fakes": [""]},
        "a non-list": {"fakes": "synthetic_llm"},
    }.items():
        effect = {"channel": "provider_loopback", "match": match}
        refusal = _load_refusal(_corpus(tmp_path / what.replace(" ", "-"), effect))
        assert refusal is not None and "fakes" in refusal, f"{what} loads: {refusal}"
