"""The send-time base64url-JSON placeholder: shared vectors, Python-issued cursors, the pipeline.

A case holds the clear fields of a base64url-JSON value; the sender encodes them just before the
request leaves, and the answer values the case declares under ``b64json_answers`` contract back
to the clear form only when they re-encode to the same bytes. The shared vector file is replayed
here and by ``crates/gdaemon/tests/http_replay/b64_json.rs``; a cursor that Python's own encoders
issue must round-trip byte for byte. The scan keeps refusing the encoded form while the clear
form, whose hash is a lowercase hex run, passes it.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any

import httpx
import pytest

from gobby.mcp_proxy.tools.skills._batch import (
    BATCH_CURSOR_PREFIX,
    BatchCursor,
    decode_batch_cursor,
    encode_batch_cursor,
)
from gobby.mcp_proxy.tools.skills._paging import (
    CursorState,
    content_hash,
    decode_cursor,
    encode_cursor,
)
from tests.contracts import corpus_v3, pilot_replay, pilot_scan, recorder_v3
from tests.contracts.b64json_placeholder import (
    ANSWERS_KEY,
    CLEAR_KEY,
    PREFIX_KEY,
    PlaceholderError,
    contract,
    expand,
)
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_v3_redact import SecretRegistry

pytestmark = pytest.mark.unit

VECTORS_PATH = Path(__file__).resolve().parent / "b64json_vectors.json"
VECTOR_COUNT = 42
# The cases the binding conditions name, each by its vector id.
REQUIRED_VECTORS = frozenset(
    {
        "RT_PAD0",
        "RT_PAD1",
        "RT_PAD2",
        "RT_KEY_ORDER",
        "RT_NON_ASCII",
        "RT_PREFIX",
        "RAW_TRUNCATED",
        "PT_PADDED",
        "PT_UNSORTED",
        "PT_RAW_UTF8",
        "PT_NOT_BASE64",
    }
)
VALUE_POINTER = "/response/value"
FAMILY = "catalog_harness_cursor"
HEAD_TAG = "head:" + "0" * 40


def _vectors() -> list[dict[str, Any]]:
    document = json.loads(VECTORS_PATH.read_text())
    return list(document["vectors"])


def _vector(vector_id: str) -> dict[str, Any]:
    return next(vector for vector in _vectors() if vector["id"] == vector_id)


def _held(value: Any) -> dict[str, Any]:
    return {"response": {"value": value}}


def _contracted_placeholder(placeholder: Mapping[str, Any]) -> dict[str, Any]:
    """The clear form contraction writes back: the clear fields and a non-empty prefix only."""
    return {key: item for key, item in placeholder.items() if key != PREFIX_KEY or item}


def _replay_problem(vector: Mapping[str, Any]) -> str | None:
    """Why ``vector`` does not replay through the Python placeholder, or None when it does."""
    kind = vector["kind"]
    if kind in {"round_trip", "raw"}:
        sent = expand({"value": vector["placeholder"]})["value"]
        if sent != vector["encoded"]:
            return f"expands to {str(sent)[:60]!r}"
        expected = _contracted_placeholder(vector["placeholder"]) if kind == "round_trip" else sent
        if contract(_held(sent), [VALUE_POINTER]) != _held(expected):
            return "does not contract back"
        return None
    if kind == "passthrough":
        held = _held(vector["value"])
        return None if contract(held, [VALUE_POINTER]) == held else "changed by contraction"
    if kind == "document":
        found = contract(vector["document"], vector["pointers"])
        return None if found == vector["contracted"] else "contracts to another document"
    if kind == "expand":
        return None if expand(vector["template"]) == vector["expanded"] else "expands otherwise"
    try:
        expand(vector["template"])
    except PlaceholderError:
        return None
    return "is not refused"


def test_shared_vectors_replay_through_the_python_placeholder() -> None:
    vectors = _vectors()
    ids = {vector["id"] for vector in vectors}
    problems = {
        vector["id"]: problem
        for vector in vectors
        if (problem := _replay_problem(vector)) is not None
    }

    assert len(vectors) == VECTOR_COUNT, f"the vector file has {len(vectors)} vectors"
    assert REQUIRED_VECTORS <= ids, f"missing vectors {sorted(REQUIRED_VECTORS - ids)}"
    assert problems == {}, f"{len(problems)} vectors do not replay: {problems}"


def test_python_paging_cursor_round_trips_byte_exact() -> None:
    state = CursorState(
        kind="file",
        view="brief",
        skill_id="synthetic-subject",
        path="synthetic/page.md",
        level=None,
        content_hash=content_hash("synthetic page"),
        offset=40,
    )
    issued = encode_cursor(state)
    placeholder = {CLEAR_KEY: asdict(state)}

    sent = expand({"value": placeholder})["value"]
    contracted = contract(_held(issued), [VALUE_POINTER])

    assert sent == issued, f"the clear form encodes to {str(sent)[:60]!r}, not Python's bytes"
    assert contracted == _held(placeholder), "Python's cursor does not contract to its fields"
    assert decode_cursor(sent, expected_kind="file") == state, "the decoder reads other fields"


def test_python_batch_cursor_round_trips_byte_exact() -> None:
    state = BatchCursor(
        names=("synthetic-alpha", "synthetic-beta"),
        levels=(("synthetic-alpha", "brief"),),
        index=1,
        offset=8,
        content_hash=content_hash("synthetic batch"),
    )
    issued = encode_batch_cursor(state)
    clear = {
        "names": list(state.names),
        "levels": dict(state.levels),
        "index": state.index,
        "offset": state.offset,
        "content_hash": state.content_hash,
        "version": state.version,
    }
    placeholder = {CLEAR_KEY: clear, PREFIX_KEY: BATCH_CURSOR_PREFIX}

    sent = expand({"value": placeholder})["value"]
    contracted = contract(_held(issued), [VALUE_POINTER])

    assert sent == issued, f"the clear form encodes to {str(sent)[:60]!r}, not Python's bytes"
    assert contracted == _held(placeholder), "Python's cursor does not contract to its fields"
    assert decode_batch_cursor(sent) == state, "the decoder reads other fields"


def _http_case(body: Any, response_body: Any = None, **extra: Any) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": f"{FAMILY}_synthetic",
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": "none",
        "tags": [HEAD_TAG],
        "ledger_key": "HTTP POST /api/synthetic",
        "request": {
            "method": "POST",
            "path": "/api/synthetic",
            "query": {},
            "headers": {},
            "body": body,
        },
        "response": {
            "status": 200,
            "headers": {"content-type": "application/json"},
            "body": response_body,
        },
        **extra,
        "mask": [],
    }


def test_recorder_sends_the_encoded_value_and_keeps_the_clear_form(tmp_path: Path) -> None:
    vector = _vector("RT_CURSOR")
    case = _http_case({"cursor": vector["placeholder"]})
    sent: list[Any] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(json.loads(request.content))
        return httpx.Response(200, json={})

    client = httpx.Client(base_url="http://127.0.0.1:9", transport=httpx.MockTransport(answer))
    with client:
        recorder_v3._send("http", case, client, None, operator={}, scratch=tmp_path)
    cursor = sent[0].get("cursor") if sent else None

    assert cursor == vector["encoded"], f"the wire carried {str(cursor)[:60]!r}"
    assert case["request"]["body"]["cursor"] == vector["placeholder"], "the case lost its fields"


@dataclass
class _EchoDaemon:
    """A group daemon stand-in whose answer carries an encoded value at two places."""

    run_home: Path
    registry: SecretRegistry
    encoded: str

    def send(self, case: Mapping[str, Any]) -> Any:
        return {
            "status": 200,
            "headers": {"content-type": "application/json"},
            "body": {"page": {"next": self.encoded, "echo": self.encoded}},
        }


def test_collection_contracts_the_declared_answer_only(tmp_path: Path) -> None:
    vector = _vector("RT_CURSOR")
    clear = vector["placeholder"]
    case = _http_case(
        {"cursor": clear},
        {"page": {"next": clear, "echo": vector["encoded"]}},
        **{ANSWERS_KEY: ["/response/body/page/next"]},
    )
    daemon = _EchoDaemon(run_home=tmp_path, registry=SecretRegistry(), encoded=vector["encoded"])

    collected = pilot_replay.collect_redact_normalize(
        case, daemon=daemon, after_pass_observation=None
    )
    page = collected.response.get("body", {}).get("page", {})

    assert page.get("next") == clear, f"the declared answer is {str(page.get('next'))[:60]!r}"
    assert page.get("echo") == vector["encoded"], "an undeclared answer was contracted"


def _corpus(tmp_path: Path, case: Mapping[str, Any]) -> Path:
    directory = tmp_path / "corpus"
    directory.mkdir()
    (directory / f"{case['name']}.json").write_text(json.dumps(case))
    manifest = {
        "schema_version": 3,
        "cases": [f"{case['name']}.json"],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
    }
    (directory / "manifest.json").write_text(json.dumps(manifest))
    return directory


def test_loader_admits_declared_answer_pointers(tmp_path: Path) -> None:
    clear = _vector("RT_CURSOR")["placeholder"]
    case = _http_case({"cursor": clear}, {"next": clear}, **{ANSWERS_KEY: ["/response/body/next"]})
    refused: str | None = None

    try:
        loaded = corpus_v3.load_cases(_corpus(tmp_path, case))
    except CorpusError as error:
        loaded, refused = [], str(error)

    assert refused is None, f"the loader refused the case: {refused}"
    assert [item.get(ANSWERS_KEY) for item in loaded] == [["/response/body/next"]]


@pytest.mark.parametrize(
    ("declared", "message"),
    [
        (["/db_delta/0/recorded"], "b64json_answers pointer '/db_delta/0/recorded' must point"),
        ("/response/body/next", "b64json_answers must be a non-empty list of JSON pointers"),
    ],
)
def test_loader_refuses_a_malformed_answer_declaration(
    tmp_path: Path, declared: Any, message: str
) -> None:
    clear = _vector("RT_CURSOR")["placeholder"]
    case = _http_case({"cursor": clear}, {"next": clear}, **{ANSWERS_KEY: declared})

    with pytest.raises(CorpusError) as refused:
        corpus_v3.load_cases(_corpus(tmp_path, case))

    assert message in str(refused.value), f"the loader said {refused.value}"


def test_scan_admits_the_clear_form_and_refuses_the_encoded_one() -> None:
    clear = _vector("RT_CURSOR")["placeholder"]
    case = _http_case({"cursor": clear})

    clear_hits = pilot_scan.proof_shape_hits(case, file="clear.json", allowed=())
    encoded_hits = pilot_scan.proof_shape_hits(expand(case), file="encoded.json", allowed=())

    assert clear_hits == [], f"the clear form is refused: {clear_hits}"
    assert encoded_hits, "the encoded form passed the scan"
