"""The shared query value vectors hold for the harness sender.

Each row's query goes through ``httpx`` exactly as the recorder sends a case request (the query
mapping as ``params``) to a mock transport, and the raw query the request carries is decoded on
its own, so the rows the Rust loader reads describe what the Python sender puts on the wire.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any
from urllib.parse import parse_qsl

import httpx
import pytest

pytestmark = pytest.mark.unit

VECTORS = Path(__file__).resolve().parent / "query_value_vectors.json"


def _rows() -> list[dict[str, Any]]:
    rows = json.loads(VECTORS.read_text())["vectors"]
    assert isinstance(rows, list), "the shared query vector file's vectors is not a list"
    return rows


def _sent_pairs(query: Any) -> list[tuple[str, str]]:
    """The decoded (key, value) pairs of the query the sender writes for ``query``, in order."""
    seen: list[httpx.Request] = []

    def answer(request: httpx.Request) -> httpx.Response:
        seen.append(request)
        return httpx.Response(204)

    with httpx.Client(
        base_url="http://127.0.0.1:47302", transport=httpx.MockTransport(answer)
    ) as client:
        client.request("GET", "/probe", params=query, headers={}, json=None)
    assert len(seen) == 1, f"the sender made {len(seen)} requests for one case request"
    assert seen[0].url.path == "/probe", f"the request went to {seen[0].url.path}"
    raw = seen[0].url.query.decode("ascii")
    return parse_qsl(raw, keep_blank_values=True, strict_parsing=bool(raw))


def test_the_vector_file_holds_rows() -> None:
    names = [row["name"] for row in _rows()]
    assert names, "the shared query vector file holds no rows"
    assert len(names) == len(set(names)), f"a row name repeats: {names}"


@pytest.mark.parametrize("row", _rows(), ids=lambda row: str(row["name"]))
def test_the_harness_sender_writes_each_row_as_its_pairs(row: dict[str, Any]) -> None:
    expected = [(str(key), str(value)) for key, value in row["pairs"]]
    assert _sent_pairs(row["query"]) == expected, (
        f"row {row['name']}: the sender's pairs differ from the shared vector"
    )
