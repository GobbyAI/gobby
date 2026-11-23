"""Multipart request bodies: sent as form data and validated by the v3 loader."""

from __future__ import annotations

import base64
import json
from email.message import Message
from email.parser import BytesParser
from email.policy import HTTP
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import corpus_v3, http_corpus
from tests.contracts.http_corpus import CorpusError

pytestmark = pytest.mark.unit

ARCHIVE = b"PK\x03\x04synthetic archive bytes"
PARTS = [
    {"name": "scope", "value": "project"},
    {
        "name": "file",
        "filename": "synthetic-skill.zip",
        "content_type": "application/zip",
        "content_base64": base64.b64encode(ARCHIVE).decode(),
    },
]


def _request(**fields: Any) -> dict[str, Any]:
    return {
        "method": "POST",
        "path": "/api/synthetic/import",
        "query": {},
        "headers": {},
        "body": None,
        **fields,
    }


def _parts(request: httpx.Request) -> list[Message]:
    head = f"Content-Type: {request.headers['content-type']}\r\n\r\n".encode()
    message = BytesParser(policy=HTTP).parsebytes(head + request.content)
    return [part for part in message.iter_parts() if isinstance(part, Message)]


def test_a_multipart_request_sends_its_parts_as_form_data() -> None:
    sent: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        sent.append(request)
        return httpx.Response(200, json={"imported": True})

    case = {"credential": "none", "request": _request(multipart=PARTS)}
    with httpx.Client(transport=httpx.MockTransport(answer), base_url="http://loopback") as client:
        http_corpus.send_case(client, case, operator={}, grant={})
    assert len(sent) == 1, f"{len(sent)} requests were sent"
    content_type = sent[0].headers.get("content-type", "")
    assert content_type.startswith("multipart/form-data; boundary="), (
        f"the request is not multipart form data: {content_type!r}"
    )
    parts = _parts(sent[0])
    got = [
        (part.get_param("name", header="content-disposition"), part.get_filename())
        for part in parts
    ]
    assert got == [("scope", None), ("file", "synthetic-skill.zip")], f"the parts differ: {got}"
    assert parts[0].get_payload(decode=True) == b"project", "the field value differs"
    assert parts[1].get_content_type() == "application/zip", "the file part's type differs"
    assert parts[1].get_payload(decode=True) == ARCHIVE, "the file part's bytes differ"
    plain = http_corpus.request_body_arguments(_request(body={"name": "synthetic"}))
    assert plain == {"json": {"name": "synthetic"}}, f"a JSON body is not sent as JSON: {plain}"


def _corpus(root: Path, request: dict[str, Any]) -> Path:
    case = {
        "schema_version": 3,
        "name": "synthetic_multipart",
        "kind": "http",
        "family": "synthetic",
        "backend": "up",
        "credential": "none",
        "ledger_key": "HTTP POST /api/synthetic/import",
        "request": request,
        "response": {"status": 200, "headers": {}, "body": None},
        "mask": [],
    }
    manifest = {
        "schema_version": 3,
        "cases": ["synthetic_multipart.json"],
        "families": {"synthetic": {"parity": "proxy", "origin": "python"}},
    }
    root.mkdir(parents=True)
    (root / "manifest.json").write_text(json.dumps(manifest))
    (root / "synthetic_multipart.json").write_text(json.dumps(case))
    return root


def _load_refusal(root: Path) -> str | None:
    try:
        corpus_v3.load_cases(root)
    except CorpusError as error:
        return str(error)
    return None


def test_the_loader_refuses_a_multipart_request_with_a_body_or_a_malformed_part(
    tmp_path: Path,
) -> None:
    accepted = _load_refusal(_corpus(tmp_path / "parts", _request(multipart=PARTS)))
    assert accepted is None, f"the loader refused a multipart request: {accepted}"
    file_part = PARTS[1]
    refused = {
        "a body beside the parts": _request(body={"name": "x"}, multipart=PARTS),
        "no parts": _request(multipart=[]),
        "a part without a name": _request(multipart=[{"value": "project"}]),
        "a file part without bytes": _request(
            multipart=[{k: v for k, v in file_part.items() if k != "content_base64"}]
        ),
        "bytes that are not base64": _request(
            multipart=[{**file_part, "content_base64": "not base64!"}]
        ),
        "a part with an unknown key": _request(multipart=[{**PARTS[0], "extra": "x"}]),
    }
    for what, request in refused.items():
        refusal = _load_refusal(_corpus(tmp_path / what.replace(" ", "-"), request))
        assert refusal is not None and "multipart" in refusal, f"{what} loads: {refusal}"
