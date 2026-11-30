"""The issued credential recipe: a provider bearer minted from the run's own key set.

A case declaring ``issued:<block>`` sends the RS256 bearer that a family file's issued token
declaration names, minted at send time over the case's wire body with the run key the provider
edge serves for that block. Every family, route, host, claim and key id here is synthetic and the
key-set host sits under the reserved ``.test`` suffix. The run keys are minted and served through
``pilot_key_set.serve_run_key_sets`` on a fake edge that is never started, so it binds nothing;
the recipe's client and the run pool both send into a transport that only counts requests, so
nothing opens a socket.

No assertion here can print a minted bearer. Each check on a value that can hold one is reduced
to a named boolean, an assertion names only the checks that failed, and no assertion expression
mentions headers, a token or recorded text, so pytest's assertion rewriting has none to show.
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
    """The token of the headers' bearer, or an empty string when they send none."""
    value = headers.get("Authorization", "")
    return value.removeprefix("Bearer ") if value.startswith("Bearer ") else ""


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


def _names_kid(token: str, kid: str) -> bool:
    try:
        return jwt.get_unverified_header(token).get("kid") == kid
    except jwt.InvalidTokenError:
        return False


def _failed(checks: Mapping[str, bool]) -> list[str]:
    """The names of the checks that do not hold; a name never carries a checked value."""
    return [name for name, held in checks.items() if not held]


def test_the_issued_recipe_mints_a_bearer_from_the_run_key_with_the_declared_claims(
    tmp_path: Path,
) -> None:
    context, counting = _context(tmp_path)
    headers = _issued_headers(context)
    token = _bearer(headers)
    claims = _verified_claims(token, context.issued_keys[BLOCK]) if token else None
    registered_values = {entry.value for entry in context.registry.entries()}
    checks = {
        "it sends no request to mint the bearer": counting.requests == [],
        "it sends a bearer": bool(token),
        "it sends the Authorization header alone": set(headers) == {"Authorization"},
        "the bearer verifies under the served run key, issuer and audience": claims is not None,
        "the serviceUrl claim is read from the wire body": (
            claims is not None and claims.get("serviceUrl") == SERVICE_URL
        ),
        "the bearer names the declared key id": bool(token)
        and _names_kid(token, DECLARATION["kid"]),
        "the bearer is registered as a secret": bool(token) and token in registered_values,
    }
    failed = _failed(checks)
    assert not failed, f"the issued recipe's bearer fails: {failed}"


def test_the_issued_recipe_placeholder_round_trips(tmp_path: Path) -> None:
    parsed = recorder_v3_credentials.parse_credential(CREDENTIAL)
    assert parsed == Credential(kind="issued", label=BLOCK), f"{CREDENTIAL} parses as {parsed}"
    context, _counting = _context(tmp_path)
    expected = {"Authorization": f"Bearer {placeholder(TOKEN_KIND)}"}
    checks: dict[str, bool] = {}
    tokens: list[str] = []
    sent: dict[str, str] = {}
    # Two sends: the registry ignores a value it already holds, and each send must redact.
    for send in range(2):
        sent = _issued_headers(context)
        token = _bearer(sent)
        tokens.append(token)
        checks[f"send {send} sends a bearer"] = bool(token)
        checks[f"send {send} redacts to the placeholder"] = (
            context.registry.redact(sent) == expected
        )
    text = json.dumps(context.registry.redact({"credential": CREDENTIAL, "sent": sent}))
    segments = {part for token in tokens for part in token.split(".") if part}
    checks["the recorded send holds no segment of a minted bearer"] = not any(
        part in text for part in segments
    )
    checks["the recorded send holds the placeholder"] = placeholder(TOKEN_KIND) in text
    failed = _failed(checks)
    assert not failed, f"the issued placeholder does not round-trip: {failed}"


def _recipe_refusal(credential: str, context: RecipeContext) -> str | None:
    """The recipe's refusal of ``credential``, or None when it sends headers for it."""
    try:
        recorder_v3_credentials.credential_headers(credential, context=context, request=REQUEST)
    except CredentialError as error:
        return str(error)
    return None


def test_the_issued_recipe_refuses_an_undeclared_block(tmp_path: Path) -> None:
    context, _counting = _context(tmp_path)
    refusal = _recipe_refusal("issued:issuer_gamma_missing", context)
    expected = "no issued token 'issuer_gamma_missing' is declared"
    refused = refusal is not None and expected in refusal
    assert refused, f"an undeclared block is not refused with {expected!r}: {refusal}"


def test_the_issued_recipe_refuses_a_run_without_its_key(tmp_path: Path) -> None:
    unkeyed, _counting = _context(tmp_path, keyed=False)
    refusal = _recipe_refusal(CREDENTIAL, unkeyed)
    expected = f"the run holds no key for the issued token {BLOCK}"
    refused = refusal is not None and expected in refusal
    assert refused, f"a run without the block's key is not refused with {expected!r}: {refusal}"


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
    elsewhere, elsewhere_refusal = _pool_send(tmp_path, OTHER, OTHER_PATH, headers)
    declared, declared_refusal = _pool_send(tmp_path, FAMILY, HOOK_PATH, headers)
    left = [request.headers.get("Authorization") for request in declared.requests]
    checks = {
        "another family's route refuses it before the transport": (
            elsewhere_refusal is not None and elsewhere.requests == []
        ),
        "the recipe mints a bearer": bool(minted),
        "its declared route admits it": declared_refusal is None,
        "the admitted send reaches the transport once": len(left) == 1,
        "the bearer that leaves is the minted one": left == [f"Bearer {minted}"],
    }
    failed = _failed(checks)
    # A policy refusal names the case and the rule it broke, never a header value.
    assert not failed, f"{failed}; refused on the declared route with: {declared_refusal}"
