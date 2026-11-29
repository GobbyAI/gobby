"""A value the daemon minted and sent to a provider edge is resolved into a later send.

An http seed step's ``capture_edge`` binds the value at a declared pointer of a body the daemon
sent one edge host to a placeholder, and a later seed step or the case's own request carries it.
Every host, pointer and path here is synthetic. The unit tests send into ``httpx.MockTransport``
clients and a synthetic edge, so nothing opens a socket. The one edge test starts the loopback
``FakeEdge`` and sends through it as an explicit proxy to a host under the reserved ``.test``
name, so its request can end only at the edge.
"""

from __future__ import annotations

import copy
import json
import ssl
from collections.abc import Mapping, Sequence
from pathlib import Path
from typing import Any
from uuid import uuid4

import httpx
import pytest

from tests.contracts import corpus_v3, pilot_minted, recorder_v3
from tests.contracts.comms.fake_edge import FakeEdge
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_v3_redact import SecretRegistry

VECTORS = json.loads(Path(pilot_minted.VECTORS_PATH).read_text())
HOST = str(VECTORS["good"]["host"])
POINTER = next(iter(VECTORS["good"]["fields"]))
PLACEHOLDER = str(VECTORS["good"]["fields"][POINTER])
MINT_PATH = "/probe/decide"
CLICK_PATH = "/probe/click"
MINT_STEP: dict[str, Any] = {
    "method": "POST",
    "path": MINT_PATH,
    "credential": "none",
    "body": {"ask": "pick one"},
    "capture_edge": VECTORS["good"],
}
CLICK_STEP: dict[str, Any] = {
    "method": "POST",
    "path": CLICK_PATH,
    "credential": "none",
    "body": {"token": PLACEHOLDER},
}
FAMILIES = {"probe": {"parity": "proxy", "origin": "python"}}
V3_ORDER = (
    "schema_version",
    "name",
    "kind",
    "family",
    "backend",
    "credential",
    "ledger_key",
    "request",
    "seed",
    "response",
    "mask",
)


class _MintingEdge:
    """A synthetic edge: the daemon side sends ``value`` at ``POINTER`` to ``HOST`` on ``mint``.

    It keeps a value only for a pointer declared for that host before the send, as the edge must.
    """

    def __init__(self, value: str) -> None:
        self.value = value
        self.declared: dict[str, list[str]] = {}
        self.kept: dict[str, dict[str, str]] = {}

    def declare_fields(self, host: str, pointers: Sequence[str]) -> None:
        self.declared[host] = list(pointers)

    def field_values(self, host: str) -> dict[str, str]:
        return dict(self.kept.get(host, {}))

    def mint(self) -> None:
        if POINTER in self.declared.get(HOST, []):
            self.kept[HOST] = {POINTER: self.value}

    def hits(self) -> list[dict[str, Any]]:
        return []

    def clear(self) -> None:
        return None


def _client(edge: _MintingEdge, seen: list[httpx.Request]) -> httpx.Client:
    """A client answering HTTP 200 with an empty object; a send to ``MINT_PATH`` mints."""

    def answer(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        if request.url.path == MINT_PATH:
            edge.mint()
        return httpx.Response(200, json={})

    return httpx.Client(base_url="http://testserver", transport=httpx.MockTransport(answer))


def _seed_refusal(
    step: Mapping[str, Any], edge: _MintingEdge | None, seen: list[httpx.Request] | None = None
) -> str | None:
    """The recorder's refusal of one seed step, or None when the step is sent and captured.

    Every request the step sends is appended to ``seen``.
    """
    try:
        recorder_v3.send_seed_http(
            _client(_MintingEdge(""), seen if seen is not None else []),
            step,
            operator={},
            registry=SecretRegistry(),
            edge=edge,
        )
    except recorder_v3.RecorderError as error:
        return str(error)
    return None


@pytest.mark.unit
def test_seed_step_returns_and_registers_the_value_the_edge_received() -> None:
    value = uuid4().hex
    registry = SecretRegistry()
    edge = _MintingEdge(value)
    captured = recorder_v3.send_seed_http(
        _client(edge, []), MINT_STEP, operator={}, registry=registry, edge=edge
    )
    assert captured == {PLACEHOLDER: value}, f"the seed captured {captured!r}"
    assert registry.redact(f"seen {value}") != f"seen {value}", (
        "the captured edge value is not registered as a run value"
    )


@pytest.mark.unit
def test_seed_step_with_a_declared_status_still_captures_the_edge_value() -> None:
    value = uuid4().hex
    registry = SecretRegistry()
    edge = _MintingEdge(value)

    def accepted(request: httpx.Request) -> httpx.Response:
        edge.mint()
        return httpx.Response(202)

    client = httpx.Client(base_url="http://testserver", transport=httpx.MockTransport(accepted))
    captured = recorder_v3.send_seed_http(
        client, {**MINT_STEP, "status": 202}, operator={}, registry=registry, edge=edge
    )
    assert captured == {PLACEHOLDER: value}, f"a seed declaring status 202 captured {captured!r}"
    assert registry.redact(f"seen {value}") != f"seen {value}", (
        "the edge value a status-declaring seed captured is not registered as a run value"
    )


@pytest.mark.unit
def test_seed_step_refuses_an_edge_that_never_receives_the_declared_value(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(pilot_minted, "MINTED_VALUE_CAP_SECONDS", 0.2)
    silent = {**MINT_STEP, "path": "/probe/quiet"}
    refusal = _seed_refusal(silent, _MintingEdge(uuid4().hex))
    assert refusal is not None and POINTER in refusal, (
        f"a seed whose edge never received the declared value was accepted: {refusal}"
    )


@pytest.mark.unit
def test_seed_step_that_captures_from_the_edge_is_refused_without_an_edge() -> None:
    seen: list[httpx.Request] = []
    refusal = _seed_refusal(MINT_STEP, None, seen)
    assert refusal is not None and "capture_edge" in refusal, (
        f"a seed that captures from the edge was sent with no edge: {refusal}"
    )
    assert [request.url.path for request in seen] == [], (
        "a seed that captures from the edge sent its request before it was refused"
    )


class _StubPool:
    """Stands in for the send policy's pool: every case gets the one minting client."""

    client_for: httpx.Client

    def __init__(self, origin: str, **_: Any) -> None:
        self.origin = origin

    def client(self, case: Mapping[str, Any]) -> httpx.Client:
        return type(self).client_for

    def close(self) -> None:
        return None


class _Daemon:
    def __init__(self, home: Path) -> None:
        self.home = home
        self.http_url = "http://127.0.0.1:1"


def _clicked_case() -> dict[str, Any]:
    case: dict[str, Any] = {
        "schema_version": 3,
        "name": "probe_minted_click",
        "kind": "http",
        "family": "probe",
        "backend": "up",
        "credential": "none",
        "ledger_key": f"HTTP POST {CLICK_PATH}",
        "request": {
            "method": "POST",
            "path": CLICK_PATH,
            "query": {},
            "headers": {},
            "body": {"token": PLACEHOLDER},
        },
        "seed": [{"http": MINT_STEP}, {"http": CLICK_STEP}],
        "response": {"status": 200, "headers": {}, "body": {}},
        "mask": [],
    }
    return case


@pytest.mark.unit
def test_an_edge_value_reaches_the_later_sends_and_never_the_case(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    from tests.contracts import pilot_send

    value = uuid4().hex
    edge = _MintingEdge(value)
    seen: list[httpx.Request] = []
    _StubPool.client_for = _client(edge, seen)
    monkeypatch.setattr(pilot_send, "ClientPool", _StubPool)
    case = _clicked_case()
    template = copy.deepcopy(case)
    home = tmp_path / "home"
    home.mkdir()
    registry = SecretRegistry()
    run: Any = object()
    recorder_v3._run_case(
        run, _Daemon(home), case, operator={}, scratch=tmp_path, edge=edge, registry=registry
    )
    clicks = [json.loads(request.content) for request in seen if request.url.path == CLICK_PATH]
    assert clicks == [{"token": value}, {"token": value}], (
        f"the later seed step and the case request did not carry the edge value: {clicks}"
    )
    assert case == template, "recording the case changed the case"
    assert registry.redact(value) != value, "the edge value is not registered"


def _ordered(fields: Mapping[str, Any]) -> dict[str, Any]:
    rank = {key: index for index, key in enumerate(V3_ORDER)}
    return dict(sorted(fields.items(), key=lambda item: rank.get(item[0], len(rank))))


def _corpus_refusal(root: Path, seed: list[dict[str, Any]]) -> str | None:
    """The loader's refusal of one case seeded by ``seed``, or None when it loads."""
    case = _ordered({**_clicked_case(), "seed": seed})
    root.mkdir(parents=True)
    manifest = {"schema_version": 3, "cases": [f"{case['name']}.json"], "families": FAMILIES}
    (root / "manifest.json").write_text(json.dumps(manifest))
    (root / f"{case['name']}.json").write_text(json.dumps(case))
    try:
        corpus_v3.load_cases(root)
    except CorpusError as error:
        return str(error)
    return None


def _edge_step(capture: Any) -> dict[str, Any]:
    return {"http": {**MINT_STEP, "capture_edge": capture}}


@pytest.mark.unit
def test_the_loader_refuses_each_malformed_capture_edge(tmp_path: Path) -> None:
    admitted = [
        row["label"]
        for row in VECTORS["malformed"]
        if _corpus_refusal(tmp_path / row["label"], [_edge_step(row["capture"])]) is None
    ]
    assert admitted == [], f"the loader admitted these capture_edge shapes: {admitted}"
    good = _corpus_refusal(tmp_path / "good", [_edge_step(VECTORS["good"])])
    assert good is None, f"the loader refused a capture_edge: {good}"


@pytest.mark.unit
def test_capture_edge_cannot_bind_a_placeholder_another_capture_bound(tmp_path: Path) -> None:
    header_step = {
        "http": {
            "method": "POST",
            "path": "/probe/stream",
            "credential": "none",
            "body": {"open": True},
            "capture_header": {"Probe-Session": PLACEHOLDER},
        }
    }
    across = _corpus_refusal(tmp_path / "across", [header_step, _edge_step(VECTORS["good"])])
    assert across is not None and "capture_edge" in across, (
        f"the loader admitted a capture_edge into a placeholder an earlier step bound: {across}"
    )
    both = {"http": {**header_step["http"], "capture_edge": VECTORS["good"]}}
    within = _corpus_refusal(tmp_path / "within", [both])
    assert within is not None and "capture_edge" in within, (
        f"the loader admitted one step capturing a header and an edge value into one "
        f"placeholder: {within}"
    )


@pytest.mark.integration
def test_the_fake_edge_keeps_a_declared_value_out_of_its_log(tmp_path: Path) -> None:
    value = uuid4().hex
    edge = FakeEdge(tmp_path)
    edge.start()
    try:
        edge.declare_fields(HOST, [POINTER])
        proxy_host, proxy_port = edge.address
        trust = ssl.create_default_context(cafile=str(edge.ca_path()))
        body = {"text": "pick one", "reply": {"choices": [{"token": value}]}}
        with httpx.Client(
            proxy=f"http://{proxy_host}:{proxy_port}", verify=trust, trust_env=False, timeout=10.0
        ) as client:
            client.post(f"https://{HOST}/send", json=body)
            client.post("https://other.corpus.test/send", json=body)
        hits = edge.hits()
        assert [hit["host"] for hit in hits] == [HOST, "other.corpus.test"], (
            f"the requests did not end at the loopback edge: {hits}"
        )
        assert edge.field_values(HOST) == {POINTER: value}, (
            f"the edge kept {edge.field_values(HOST)!r} for the declared pointer"
        )
        assert edge.field_values("other.corpus.test") == {}, (
            "the edge kept a value for a host with no declaration"
        )
        assert value not in json.dumps(hits), "the declared value entered the edge's log"
    finally:
        edge.stop()


def _proxied(edge: FakeEdge) -> httpx.Client:
    """A client that can reach only ``edge``: it is the explicit proxy, trusted by its own CA."""
    proxy_host, proxy_port = edge.address
    trust = ssl.create_default_context(cafile=str(edge.ca_path()))
    return httpx.Client(
        proxy=f"http://{proxy_host}:{proxy_port}", verify=trust, trust_env=False, timeout=10.0
    )


def _token_body(value: str) -> dict[str, Any]:
    return {"text": "pick one", "reply": {"choices": [{"token": value}]}}


@pytest.mark.integration
def test_the_fake_edge_keeps_the_first_value_a_body_holds_at_a_pointer(tmp_path: Path) -> None:
    first, later = uuid4().hex, uuid4().hex
    edge = FakeEdge(tmp_path)
    edge.start()
    try:
        edge.declare_fields(HOST, [POINTER])
        with _proxied(edge) as client:
            client.post(f"https://{HOST}/send", json=_token_body(first))
            client.post(f"https://{HOST}/send", json=_token_body(later))
        assert [hit["host"] for hit in edge.hits()] == [HOST, HOST], (
            f"the requests did not end at the loopback edge: {edge.hits()}"
        )
        assert edge.field_values(HOST) == {POINTER: first}, (
            f"a later body changed the kept value: {edge.field_values(HOST)!r}"
        )
    finally:
        edge.stop()


@pytest.mark.integration
def test_a_redeclaration_drops_the_values_the_fake_edge_kept(tmp_path: Path) -> None:
    first, later = uuid4().hex, uuid4().hex
    edge = FakeEdge(tmp_path)
    edge.start()
    try:
        edge.declare_fields(HOST, [POINTER])
        with _proxied(edge) as client:
            client.post(f"https://{HOST}/send", json=_token_body(first))
            assert edge.field_values(HOST) == {POINTER: first}, (
                f"the edge kept {edge.field_values(HOST)!r} before the redeclaration"
            )
            edge.declare_fields(HOST, [POINTER])
            dropped = edge.field_values(HOST)
            client.post(f"https://{HOST}/send", json=_token_body(later))
        assert dropped == {}, f"a redeclaration kept the earlier value: {dropped!r}"
        assert edge.field_values(HOST) == {POINTER: later}, (
            f"after a redeclaration the edge kept {edge.field_values(HOST)!r}"
        )
    finally:
        edge.stop()


@pytest.mark.integration
def test_the_fake_edge_keeps_nothing_from_a_body_that_is_not_json(tmp_path: Path) -> None:
    value = uuid4().hex
    edge = FakeEdge(tmp_path)
    edge.start()
    try:
        edge.declare_fields(HOST, [POINTER])
        with _proxied(edge) as client:
            client.post(
                f"https://{HOST}/send",
                content=json.dumps(_token_body(value)),
                headers={"content-type": "text/plain"},
            )
            client.post(
                f"https://{HOST}/send",
                content=f'{{"reply": {{"choices": [{{"token": "{value}"',
                headers={"content-type": "application/json"},
            )
        assert [hit["host"] for hit in edge.hits()] == [HOST, HOST], (
            f"the requests did not end at the loopback edge: {edge.hits()}"
        )
        assert edge.field_values(HOST) == {}, (
            f"the edge kept {edge.field_values(HOST)!r} from a body that is not JSON"
        )
    finally:
        edge.stop()
