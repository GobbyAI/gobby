"""The issued credential recipe: a provider bearer minted from the run's own key set.

A case declaring ``issued:<block>`` sends the RS256 bearer that a family file's issued token
declaration names, minted at send time over the case's wire body with the run key the provider
edge serves for that block. Every family, route, host, claim and key id here is synthetic and the
key-set host sits under the reserved ``.test`` suffix. The key set is served by a recording edge
that only stores what it is handed, the recipe's client answers from a mock transport that counts
every request, and the policy sends go into a counting transport, so nothing opens a socket.
"""

from __future__ import annotations

import json
import secrets
from collections.abc import Mapping
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

import httpx
import jwt
import pytest

from tests.contracts import pilot_key_set, recorder_v3_credentials
from tests.contracts.pilot_policy import SendRefusedError
from tests.contracts.pilot_send import PolicyTransport
from tests.contracts.recorder_v3_credentials import (
    CREDENTIAL_KINDS,
    Credential,
    CredentialError,
    RecipeContext,
)
from tests.contracts.recorder_v3_redact import SecretRegistry, placeholder

pytestmark = pytest.mark.unit

ORIGIN = "http://127.0.0.1:47305"
FAMILY = "synthetic_issuer_gamma"
OTHER = "synthetic_issuer_delta"
BLOCK = "issuer_gamma_inbound"
CREDENTIAL = f"issued:{BLOCK}"
HOOK_ROUTE = {"method": "POST", "route": "/api/synthetic-gamma/hooks/{hook_name}"}
OTHER_ROUTE = {"method": "POST", "route": "/api/synthetic-delta/hooks/{hook_name}"}
HOOK_PATH = "/api/synthetic-gamma/hooks/inbound"
ISSUER = "https://issuer.synthetic.test"
AUDIENCE = "synthetic-gamma-app-id"
SERVICE_URL = "https://service.synthetic.test/gamma/"
KEY_SET_URL = "https://keys.synthetic-issuer.test/v1/gamma-keys"
DECLARATION: dict[str, Any] = {
    "route": "POST /api/synthetic-gamma/hooks/{hook_name}",
    "header": "Authorization",
    "value": "Bearer {token}",
    "key_set": KEY_SET_URL,
    "kid": "synthetic-gamma-kid-1",
    "claims": {"iss": ISSUER, "aud": AUDIENCE},
    "body_claims": {"serviceUrl": "/serviceUrl"},
    "lifetime_seconds": 300,
}
BODY = {"type": "message", "serviceUrl": SERVICE_URL, "text": "a synthetic inbound"}
REQUEST = {"method": "POST", "path": HOOK_PATH, "query": {}, "headers": {}, "body": BODY}
TOKEN_KIND = "issued_token"


class _RecordingEdge:
    """Stores each reply the run serves; it stands in for the provider edge and binds nothing."""

    def __init__(self) -> None:
        self.replies: dict[tuple[str, str, str], Any] = {}

    def serve_reply(self, host: str, method: str, path: str, body: Any) -> None:
        self.replies[(host, method, path)] = body


class _Counting(httpx.BaseTransport):
    """Answers every request it receives and counts it; it stands in for the socket."""

    def __init__(self) -> None:
        self.requests: list[httpx.Request] = []

    def handle_request(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        return httpx.Response(200, json={})


def _families() -> dict[str, dict[str, Any]]:
    return {
        FAMILY: {
            "family": FAMILY,
            "cannot_record": [],
            "admits": [],
            "routes": {"hooks": [HOOK_ROUTE]},
            "issued_tokens": {BLOCK: dict(DECLARATION)},
        },
        OTHER: {
            "family": OTHER,
            "cannot_record": [],
            "admits": [],
            "routes": {"hooks": [OTHER_ROUTE]},
        },
    }


def _context(
    tmp_path: Path, *, keyed: bool = True
) -> tuple[RecipeContext, _RecordingEdge, _Counting]:
    """A recipe context holding the declaration and, when ``keyed``, the run key it is served
    under; returns the context, the edge that serves the key set and the client's counter."""
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    edge = _RecordingEdge()
    keys = pilot_key_set.serve_run_key_sets(edge, {BLOCK: DECLARATION}) if keyed else {}
    counting = _Counting()
    context = RecipeContext(
        run_home=home,
        client=httpx.Client(base_url=ORIGIN, transport=counting, trust_env=False),
        operator=operator,
        registry=SecretRegistry(),
        issued_tokens={BLOCK: DECLARATION},
        issued_keys=keys,
    )
    return context, edge, counting


def _assert_issued_kind() -> None:
    assert "issued" in CREDENTIAL_KINDS, "the issued credential kind is not a recipe kind"


def _bearer(headers: Mapping[str, str]) -> str:
    value = headers.get("Authorization", "")
    assert value.startswith("Bearer "), f"the recipe sends no bearer: {sorted(headers)}"
    return value.removeprefix("Bearer ")


def test_the_issued_recipe_mints_a_bearer_from_the_run_key_set_with_the_declared_claims(
    tmp_path: Path,
) -> None:
    _assert_issued_kind()
    context, edge, counting = _context(tmp_path)
    headers = recorder_v3_credentials.credential_headers(
        CREDENTIAL, context=context, request=REQUEST
    )
    assert set(headers) == {"Authorization"}, f"the recipe sends {sorted(headers)}"
    token = _bearer(headers)
    parts = urlsplit(KEY_SET_URL)
    served = edge.replies.get((str(parts.hostname), "GET", parts.path))
    assert isinstance(served, Mapping), "the run serves no key set at the declared URL"
    published = jwt.PyJWKSet.from_dict(dict(served))[DECLARATION["kid"]]
    claims = jwt.decode(
        token, published.key, algorithms=[pilot_key_set.ALGORITHM], audience=AUDIENCE, issuer=ISSUER
    )
    assert claims.get("serviceUrl") == SERVICE_URL, "the body claim is not read from the wire body"
    assert jwt.get_unverified_header(token).get("kid") == DECLARATION["kid"], "another key id"
    registered = {entry.value for entry in context.registry.entries()}
    assert token in registered, "the minted bearer is not registered"
    assert counting.requests == [], "the recipe sent a request to mint the bearer"


def test_the_issued_recipe_placeholder_round_trips(tmp_path: Path) -> None:
    _assert_issued_kind()
    parsed = recorder_v3_credentials.parse_credential(CREDENTIAL)
    assert parsed == Credential(kind="issued", label=BLOCK), f"{CREDENTIAL} parses as {parsed}"
    context, _edge, _counting = _context(tmp_path)
    expected = {"Authorization": f"Bearer {placeholder(TOKEN_KIND)}"}
    tokens = []
    for _send in range(2):
        headers = recorder_v3_credentials.credential_headers(
            CREDENTIAL, context=context, request=REQUEST
        )
        tokens.append(_bearer(headers))
        redacted = context.registry.redact(headers)
        assert redacted == expected, f"the recorded bearer is not the placeholder: {redacted}"
    assert tokens[0] != tokens[1], "two sends carry the same bearer"
    text = json.dumps(context.registry.redact({"credential": CREDENTIAL, "sent": headers}))
    leaked = [token for token in tokens for part in token.split(".") if part in text]
    assert not leaked, "a recorded send holds a segment of the minted bearer"


def test_the_issued_recipe_refuses_an_undeclared_block_or_a_run_without_its_key(
    tmp_path: Path,
) -> None:
    _assert_issued_kind()
    context, _edge, _counting = _context(tmp_path / "declared")
    with pytest.raises(CredentialError, match="no issued token 'issuer_gamma_missing' is declared"):
        recorder_v3_credentials.credential_headers(
            "issued:issuer_gamma_missing", context=context, request=REQUEST
        )
    unkeyed, _edge, _counting = _context(tmp_path / "unkeyed", keyed=False)
    with pytest.raises(CredentialError, match=f"the run holds no key for the issued token {BLOCK}"):
        recorder_v3_credentials.credential_headers(CREDENTIAL, context=unkeyed, request=REQUEST)


def _policy_send(
    tmp_path: Path, case: Mapping[str, Any], headers: Mapping[str, str]
) -> tuple[_Counting, str | None]:
    counting = _Counting()
    transport = PolicyTransport(
        counting, case=case, run_root=tmp_path / "run", origin=ORIGIN, families=_families()
    )
    request = case["request"]
    with httpx.Client(transport=transport, trust_env=False) as client:
        try:
            client.request(
                request["method"], f"{ORIGIN}{request['path']}", headers=dict(headers), json=BODY
            )
        except SendRefusedError as error:
            return counting, str(error)
    return counting, None


def _case(family: str, path: str) -> dict[str, Any]:
    return {
        "name": f"{family}_probe",
        "kind": "http",
        "family": family,
        "credential": CREDENTIAL,
        "request": {**REQUEST, "path": path},
    }


def test_a_recipe_minted_bearer_reaches_the_transport_only_on_its_declared_route(
    tmp_path: Path,
) -> None:
    _assert_issued_kind()
    context, _edge, _counting = _context(tmp_path)
    headers = recorder_v3_credentials.credential_headers(
        CREDENTIAL, context=context, request=REQUEST
    )
    counting, refusal = _policy_send(tmp_path, _case(FAMILY, HOOK_PATH), headers)
    assert refusal is None, f"the minted bearer on its declared route is refused: {refusal}"
    assert len(counting.requests) == 1, "the admitted send did not reach the transport once"
    sent = counting.requests[0].headers.get("Authorization")
    assert sent == headers["Authorization"], "the sent bearer is not the minted one"
    counting, refusal = _policy_send(
        tmp_path, _case(OTHER, "/api/synthetic-delta/hooks/inbound"), headers
    )
    assert refusal is not None and counting.requests == [], (
        "the minted bearer reached the transport on another family's route"
    )
