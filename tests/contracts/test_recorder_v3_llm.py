"""The recorder's llm_edge channel, the declared status of a seed http step and their loaders.

Everything runs in-process: a started loopback edge stands in for the recording process's shared
edge, and an httpx mock transport stands in for the daemon a seed step reaches.
"""

from __future__ import annotations

import json
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import corpus_v3, recorder_v3_engines, recorder_v3_llm
from tests.contracts.http_corpus import CorpusError
from tests.contracts.llm_edge import COMPLETIONS_PATH, EMBEDDINGS_PATH, LlmEdge
from tests.contracts.recorder_v3_support import RecorderError, send_seed_http

DIM = 8
MARKER = "You are a corpus capture probe."
PAGES = [{"entities": []}, {"entities": [{"entity": "Faro", "entity_type": "place"}]}]
SCRIPT = {
    "completions": [{"route": "probe", "marker": MARKER, "pages": PAGES}],
    "embeddings": [{"axis": 1, "texts": ["Faro"]}],
}


@pytest.fixture
def shared(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[LlmEdge]:
    """A started edge served as the recording process's shared edge, and a scripts directory."""
    (tmp_path / "probe.json").write_text(json.dumps(SCRIPT))
    monkeypatch.setattr(recorder_v3_llm, "SCRIPTS_DIR", tmp_path)
    with LlmEdge(dim=DIM) as running:
        monkeypatch.setattr(recorder_v3_engines, "shared_edge", lambda: running)
        yield running


def _effect(**match: Any) -> dict[str, Any]:
    return {"channel": "llm_edge", "match": {"script": "probe.json", **match}}


def _post(edge: LlmEdge, path: str, body: dict[str, Any]) -> int:
    base = edge.base_url.removesuffix("/v1")
    with httpx.Client(base_url=base, timeout=10.0, trust_env=False) as client:
        return client.post(path, json=body).status_code


def _chat() -> dict[str, Any]:
    messages = [{"role": "system", "content": MARKER}, {"role": "user", "content": "x"}]
    return {
        "model": "corpus-chat",
        "messages": messages,
        "response_format": {"type": "json_object"},
    }


def test_prime_loads_the_case_script_and_leaves_other_cases_alone(shared: LlmEdge) -> None:
    assert recorder_v3_llm.prime_llm_edge([{"channel": "pg_notify", "match": {}}]) is None
    assert shared.pages_left() == 0, "a case without the channel scripted the edge"
    assert recorder_v3_llm.prime_llm_edge([_effect()]) is shared
    assert shared.pages_left() == len(PAGES)
    assert shared.hits() == [], "the prime did not open a fresh edge log"


def test_capture_keeps_completion_hits_in_order_and_unscripts_the_edge_on_exit(
    shared: LlmEdge, tmp_path: Path
) -> None:
    edge = recorder_v3_llm.prime_llm_edge([_effect()])
    assert edge is shared
    capture = recorder_v3_llm.LlmEdgeCapture(edge, {}, run_url="unused", seed_dir=tmp_path)
    with capture:
        assert _post(edge, EMBEDDINGS_PATH, {"model": "corpus-embed", "input": ["Faro"]}) == 200
        assert [_post(edge, COMPLETIONS_PATH, _chat()) for _ in PAGES] == [200, 200]
        kept = capture.drain()
    assert [(hit["route"], hit["page"], hit["status"]) for hit in kept] == [
        ("probe", 0, 200),
        ("probe", 1, 200),
    ]
    assert all("body_sha256" not in hit for hit in kept), "a prompt digest was recorded"
    assert edge.pages_left() == 0
    assert _post(edge, COMPLETIONS_PATH, _chat()) == 404, "the edge kept the case's script"


def test_capture_refuses_pages_the_daemon_never_asked_for(
    shared: LlmEdge, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(recorder_v3_llm, "SETTLE_CAP_SECONDS", 0.2)
    edge = recorder_v3_llm.prime_llm_edge([_effect()])
    assert edge is shared
    with recorder_v3_llm.LlmEdgeCapture(edge, {}, run_url="unused", seed_dir=tmp_path) as capture:
        with pytest.raises(RecorderError, match="2 scripted edge pages were never asked for"):
            capture.drain()


def _seed_client(status: int, seen: list[httpx.Request]) -> httpx.Client:
    def answer(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(status, json={"run_id": "probe"})

    return httpx.Client(base_url="http://testserver", transport=httpx.MockTransport(answer))


def test_seed_http_step_accepts_exactly_its_declared_status() -> None:
    step = {"method": "POST", "path": "/memory/dream", "credential": "none", "status": 202}
    seen: list[httpx.Request] = []
    send_seed_http(_seed_client(202, seen), step, operator={})
    assert len(seen) == 1
    with pytest.raises(RecorderError, match="answered 200, not 202"):
        send_seed_http(_seed_client(200, seen), step, operator={})


@pytest.mark.parametrize("declared", [200, 201, True, "202"], ids=["200", "201", "bool", "text"])
def test_seed_http_step_refuses_a_declared_status_that_is_not_another_int(declared: Any) -> None:
    step = {"method": "POST", "path": "/memory/dream", "credential": "none", "status": declared}
    seen: list[httpx.Request] = []
    with pytest.raises(RecorderError, match="declares status"):
        send_seed_http(_seed_client(202, seen), step, operator={})
    assert seen == [], "a malformed step was sent"


def test_loader_accepts_an_llm_edge_side_effect_only_with_a_script_name() -> None:
    corpus_v3._check_side_effect(_effect(settle="probe.sql"), "probe.json")
    for match in ({}, {"script": ""}, {"script": "probe.json", "settle": 1}):
        with pytest.raises(CorpusError, match="an llm_edge side effect needs a script"):
            corpus_v3._check_side_effect({"channel": "llm_edge", "match": match}, "probe.json")
