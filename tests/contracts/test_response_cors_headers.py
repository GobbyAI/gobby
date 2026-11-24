"""A case that opts in with ``cors_headers`` keeps its access-control-* response headers.

The shared response normalizer keeps only its allowlist, so a CORS answer would record nothing
of what makes it a CORS answer. A case that sets ``cors_headers`` to true also keeps every
``access-control-`` header, after the allowlisted ones and in name order, so its bytes are
stable. Cases without the key record exactly what they recorded before.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import httpx
import pytest

from tests.contracts import corpus_v3, http_corpus
from tests.contracts.http_corpus import CorpusError

pytestmark = pytest.mark.unit

V3_DIR = Path(__file__).resolve().parent / "v3"
FAMILY = "cors_probe"
ORIGIN = "http://localhost:5173"
CORS_ANSWER = {
    "content-type": "text/plain; charset=utf-8",
    "access-control-allow-origin": ORIGIN,
    "access-control-allow-methods": "GET, OPTIONS",
    "access-control-allow-credentials": "true",
    "access-control-max-age": "600",
    "set-cookie": "synthetic=1; Path=/",
    "vary": "Origin",
}


def _probe_case(name: str, **extra: Any) -> dict[str, Any]:
    """A minimal valid http case; ``extra`` keys go between ``response`` and ``mask``."""
    return {
        "schema_version": 3,
        "name": name,
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": "none",
        "ledger_key": "HTTP OPTIONS /api/cors-probe",
        "request": {
            "method": "OPTIONS",
            "path": "/api/cors-probe",
            "query": {},
            "headers": {"Origin": ORIGIN, "Access-Control-Request-Method": "GET"},
            "body": None,
        },
        "response": {"status": 200, "headers": {}, "body": "OK"},
        **extra,
        "mask": [],
    }


def _loaded(root: Path, case: dict[str, Any]) -> bool:
    """Whether the schema 3 loader accepts a corpus holding only ``case``."""
    root.mkdir(parents=True, exist_ok=True)
    (root / f"{case['name']}.json").write_text(json.dumps(case))
    manifest = {
        "schema_version": 3,
        "cases": [f"{case['name']}.json"],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
    }
    (root / "manifest.json").write_text(json.dumps(manifest))
    try:
        corpus_v3.load_cases(root)
    except CorpusError:
        return False
    return True


def test_an_opted_in_case_keeps_its_access_control_headers_in_name_order() -> None:
    answer = httpx.Response(200, headers=CORS_ANSWER, text="OK")
    recorded = http_corpus.normalize_response({"mask": [], "cors_headers": True}, answer)
    assert list(recorded["headers"].items()) == [
        ("content-type", "text/plain; charset=utf-8"),
        ("access-control-allow-credentials", "true"),
        ("access-control-allow-methods", "GET, OPTIONS"),
        ("access-control-allow-origin", ORIGIN),
        ("access-control-max-age", "600"),
    ], "an opted-in case does not keep exactly its allowlisted and access-control-* headers"


def test_the_loader_accepts_a_case_that_opts_in_to_cors_headers(tmp_path: Path) -> None:
    accepted = _loaded(tmp_path / "corpus", _probe_case("cors_probe_opted_in", cors_headers=True))
    assert accepted, "the schema 3 loader refuses the cors_headers key"


@pytest.mark.parametrize("value", [False, "true", 1, None])
def test_the_loader_refuses_a_cors_headers_value_other_than_true(
    tmp_path: Path, value: object
) -> None:
    accepted = _loaded(tmp_path / "corpus", _probe_case("cors_probe_bad_value", cors_headers=value))
    assert not accepted, f"the schema 3 loader accepts cors_headers {value!r}"


def test_a_case_without_the_key_keeps_only_its_allowlisted_headers() -> None:
    answer = httpx.Response(200, headers=CORS_ANSWER, text="OK")
    recorded = http_corpus.normalize_response({"mask": []}, answer)
    assert recorded["headers"] == {"content-type": "text/plain; charset=utf-8"}


def test_the_landed_preflight_case_pins_its_cors_answer_headers() -> None:
    case = json.loads((V3_DIR / "tasks_http_list_preflight.json").read_text())
    headers = case["response"]["headers"]
    pinned = (
        case.get("cors_headers") is True
        and headers.get("access-control-allow-origin") == case["request"]["headers"]["Origin"]
        and "GET" in headers.get("access-control-allow-methods", "")
    )
    assert pinned, "the preflight case does not record the CORS headers of its answer"
