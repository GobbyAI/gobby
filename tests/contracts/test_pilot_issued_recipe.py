"""The issued credential recipe: a provider bearer minted from the run's own key set.

A case declaring ``issued:<block>`` sends the RS256 bearer that a family file's issued token
declaration names, minted at send time over the case's wire body with the run key the provider
edge serves for that block. Every family, route, host, claim and key id here is synthetic and the
key-set host sits under the reserved ``.test`` suffix. The run keys are minted and served through
``pilot_key_set.serve_run_key_sets`` on a fake edge that is never started, so it binds nothing;
the recipe's client and the run pool both send into a transport that only counts requests, so
nothing opens a socket.

No assertion here prints a minted bearer: every check on a value that can hold one is reduced to
a boolean before it is asserted.
"""

from __future__ import annotations

import json
import secrets
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import httpx
import jwt
import pytest

from tests.contracts import pilot_key_set, pilot_send, recorder_daemon_v3, recorder_v3_credentials
from tests.contracts.comms.fake_edge import FakeEdge
from tests.contracts.pilot_policy import SendRefusedError
from tests.contracts.recorder_v3_credentials import Credential, CredentialError, RecipeContext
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
OTHER_PATH = "/api/synthetic-delta/hooks/inbound"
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


def _context(tmp_path: Path, *, keyed: bool = True) -> tuple[RecipeContext, _Counting]:
    """A recipe context holding the declaration and, when ``keyed``, the run key a fake edge
    serves it under; returns the context and the counter behind the recipe's client."""
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    edge = FakeEdge(tmp_path / "edge")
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
    return context, counting


def _issued_headers(context: RecipeContext) -> dict[str, str]:
    return recorder_v3_credentials.credential_headers(CREDENTIAL, context=context, request=REQUEST)


def _bearer(headers: Mapping[str, str]) -> str:
    value = headers.get("Authorization", "")
    is_bearer = value.startswith("Bearer ") and len(value) > len("Bearer ")
    assert is_bearer, f"the recipe sends no bearer; it sends the headers {sorted(headers)}"
    return value.removeprefix("Bearer ")


def _verified_claims(token: str, key: pilot_key_set.RunKey) -> dict[str, Any] | None:
    try:
        return jwt.decode(
            token,
            key.private_key.public_key(),
            algorithms=[pilot_key_set.ALGORITHM],
            audience=AUDIENCE,
            issuer=ISSUER,
        )
    except jwt.InvalidTokenError:
        return None


def test_the_issued_recipe_mints_a_bearer_from_the_run_key_with_the_declared_claims(
    tmp_path: Path,
) -> None:
    context, counting = _context(tmp_path)
    headers = _issued_headers(context)
    token = _bearer(headers)
    assert sorted(headers) == ["Authorization"], f"the recipe also sends {sorted(headers)}"
    claims = _verified_claims(token, context.issued_keys[BLOCK])
    verified = claims is not None
    assert verified, "the bearer does not verify under the served run key, issuer and audience"
    assert claims is not None
    assert claims.get("serviceUrl") == SERVICE_URL, "the body claim is not read from the wire body"
    kid = jwt.get_unverified_header(token).get("kid")
    assert kid == DECLARATION["kid"], f"the bearer names the key id {kid!r}"
    registered = token in {entry.value for entry in context.registry.entries()}
    assert registered, "the minted bearer is not registered"
    assert counting.requests == [], "the recipe sent a request to mint the bearer"


def test_the_issued_recipe_placeholder_round_trips(tmp_path: Path) -> None:
    parsed = recorder_v3_credentials.parse_credential(CREDENTIAL)
    assert parsed == Credential(kind="issued", label=BLOCK), f"{CREDENTIAL} parses as {parsed}"
    context, _counting = _context(tmp_path)
    expected = {"Authorization": f"Bearer {placeholder(TOKEN_KIND)}"}
    tokens: list[str] = []
    sent: dict[str, str] = {}
    for send in range(2):
        sent = _issued_headers(context)
        tokens.append(_bearer(sent))
        redacted_to_placeholder = context.registry.redact(sent) == expected
        assert redacted_to_placeholder, f"send {send}: the recorded bearer is not the placeholder"
    text = json.dumps(context.registry.redact({"credential": CREDENTIAL, "sent": sent}))
    holds_a_segment = any(part in text for token in tokens for part in token.split("."))
    assert not holds_a_segment, "a recorded send holds a segment of the minted bearer"
    assert placeholder(TOKEN_KIND) in text, "the recorded send does not hold the placeholder"


def test_the_issued_recipe_refuses_an_undeclared_block_or_a_run_without_its_key(
    tmp_path: Path,
) -> None:
    context, _counting = _context(tmp_path / "declared")
    with pytest.raises(CredentialError, match="no issued token 'issuer_gamma_missing' is declared"):
        recorder_v3_credentials.credential_headers(
            "issued:issuer_gamma_missing", context=context, request=REQUEST
        )
    unkeyed, _counting = _context(tmp_path / "unkeyed", keyed=False)
    with pytest.raises(CredentialError, match=f"the run holds no key for the issued token {BLOCK}"):
        recorder_v3_credentials.credential_headers(CREDENTIAL, context=unkeyed, request=REQUEST)


def _pool_send(
    tmp_path: Path, family: str, path: str, headers: Mapping[str, str]
) -> tuple[_Counting, str | None]:
    """Send ``headers`` on ``path`` for a case of ``family`` through the run pool; return the
    counter behind the pool and the policy's refusal, or None when the send was admitted."""
    run_root = tmp_path / "run"
    daemon = recorder_daemon_v3.RecorderDaemon(
        http_url=ORIGIN, ws_port=0, home=run_root / ".gobby-home", project_dir=run_root, pid=0
    )
    case = {
        "name": f"{family}_probe",
        "kind": "http",
        "family": family,
        "credential": CREDENTIAL,
        "request": {**REQUEST, "path": path},
    }
    counting = _Counting()
    pool = pilot_send.run_pool(
        daemon, ORIGIN, SecretRegistry(), transport=counting, families=_families()
    )
    try:
        pool.client(case).post(path, headers=dict(headers), json=BODY)
    except SendRefusedError as error:
        return counting, str(error)
    finally:
        pool.close()
    return counting, None


def test_a_recipe_minted_bearer_reaches_the_transport_only_on_its_declared_route(
    tmp_path: Path,
) -> None:
    context, _counting = _context(tmp_path)
    headers = _issued_headers(context)
    minted = _bearer(headers)
    counting, refusal = _pool_send(tmp_path, FAMILY, HOOK_PATH, headers)
    assert refusal is None, f"the minted bearer on its declared route is refused: {refusal}"
    assert len(counting.requests) == 1, "the admitted send did not reach the transport once"
    sent_minted = counting.requests[0].headers.get("Authorization") == f"Bearer {minted}"
    assert sent_minted, "the bearer that left is not the minted one"
    counting, refusal = _pool_send(tmp_path, OTHER, OTHER_PATH, headers)
    refused = refusal is not None and counting.requests == []
    assert refused, "the minted bearer reached the transport on another family's route"
