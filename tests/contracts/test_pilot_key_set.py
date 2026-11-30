"""A per-run key set served by the provider edge verifies a token issued at send time.

Every host, header, claim and key id here is synthetic, and the key-set host sits under the
reserved ``.test`` suffix, which never resolves. Each fetch runs only after the process proxy
points at a loopback fake edge that answers every host itself and forwards nothing, and each test
that fetches asserts the edge logged the fetch, so no request can leave the machine. Keys are
minted in the test or by the run under test and live only in memory.
"""

from __future__ import annotations

import base64
import json
import time
import urllib.request
from collections.abc import Iterator
from pathlib import Path
from typing import Any

import jwt
import pytest
from cryptography.hazmat.primitives.asymmetric import rsa
from jwt import PyJWKClient

from tests.contracts import pilot_key_set
from tests.contracts.comms.fake_edge import FakeEdge

pytestmark = pytest.mark.unit

KEY_SET_HOST = "keys.synthetic-issuer.test"
KEY_SET_PATH = "/v1/synthetic-keys"
KEY_SET_URL = f"https://{KEY_SET_HOST}{KEY_SET_PATH}"
OTHER_KEY_SET_PATH = "/v2/synthetic-keys"
LOOPBACK_NO_PROXY = "127.0.0.1,localhost,::1"
ISSUER = "https://issuer.synthetic.test"
AUDIENCE = "synthetic-app-id"
SERVICE_URL = "https://service.synthetic.test/region/"
BODY = json.dumps(
    {"type": "message", "serviceUrl": SERVICE_URL, "text": "a synthetic inbound"},
    separators=(",", ":"),
).encode()
NOW = 1700000000
LIFETIME = 300
DECLARATION: dict[str, Any] = {
    "header": "Authorization",
    "value": "Bearer {token}",
    "key_set": KEY_SET_URL,
    "kid": "synthetic-kid-1",
    "claims": {"iss": ISSUER, "aud": AUDIENCE},
    "body_claims": {"serviceUrl": "/serviceUrl"},
    "lifetime_seconds": LIFETIME,
}
SECOND_DECLARATION: dict[str, Any] = {
    **DECLARATION,
    "key_set": f"https://{KEY_SET_HOST}{OTHER_KEY_SET_PATH}",
    "kid": "synthetic-kid-2",
}
# Members of an RSA JSON web key that only a private key carries.
PRIVATE_MEMBERS = frozenset({"d", "p", "q", "dp", "dq", "qi", "oth"})


def _segment(token: str, index: int) -> dict[str, Any]:
    part = token.split(".")[index]
    decoded = json.loads(base64.urlsafe_b64decode(part + "=" * (-len(part) % 4)))
    assert isinstance(decoded, dict), f"token segment {index} is not a JSON object"
    return decoded


@pytest.fixture
def edge(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[FakeEdge]:
    """A started fake edge with this process's HTTPS routed through it before any fetch."""
    started = FakeEdge(tmp_path)
    started.start()
    try:
        host, port = started.address
        assert port != 0, "the fake edge bound no port"
        for name in ("HTTPS_PROXY", "https_proxy"):
            monkeypatch.setenv(name, f"http://{host}:{port}")
        for name in ("NO_PROXY", "no_proxy"):
            monkeypatch.setenv(name, LOOPBACK_NO_PROXY)
        monkeypatch.setenv("SSL_CERT_FILE", str(started.ca_path()))
        yield started
    finally:
        started.stop()


def _fetch(url: str) -> Any:
    with urllib.request.build_opener().open(url, timeout=10) as reply:
        return json.loads(reply.read().decode("utf-8"))


def test_each_run_key_set_publishes_only_the_public_half_of_a_fresh_key() -> None:
    first = pilot_key_set.mint_run_key(DECLARATION["kid"])
    second = pilot_key_set.mint_run_key(DECLARATION["kid"])
    document = pilot_key_set.key_set([first])
    keys = document.get("keys")
    assert isinstance(keys, list) and len(keys) == 1, f"the key set serves {keys!r}, not one key"
    served = keys[0]
    assert served.get("kid") == DECLARATION["kid"], f"the served key id is {served.get('kid')!r}"
    assert served.get("kty") == "RSA" and served.get("alg") == pilot_key_set.ALGORITHM, (
        f"the served key is {served.get('kty')!r} for {served.get('alg')!r}"
    )
    assert not PRIVATE_MEMBERS & set(served), (
        f"the key set publishes private members {sorted(PRIVATE_MEMBERS & set(served))}"
    )
    public = json.loads(jwt.algorithms.RSAAlgorithm.to_jwk(first.private_key.public_key()))
    assert (served.get("n"), served.get("e")) == (public["n"], public["e"]), (
        "the served key is not the run key's public half"
    )
    other = pilot_key_set.key_set([second])["keys"][0]
    assert other.get("n") != served.get("n"), "two runs served the same key"
    assert public["n"] not in repr(first), "the run key's repr shows its key"


def test_an_issued_token_carries_the_declared_and_body_claims_signed_by_the_run_key() -> None:
    key = pilot_key_set.mint_run_key(DECLARATION["kid"])
    token = pilot_key_set.issue_token(DECLARATION, key, body=BODY, now=NOW)
    assert token.count(".") == 2, f"the issued token {token!r} is not a compact JWS"
    header = _segment(token, 0)
    assert header == {"alg": pilot_key_set.ALGORITHM, "kid": DECLARATION["kid"], "typ": "JWT"}, (
        f"the token header is {header}"
    )
    claims = jwt.decode(
        token,
        key.private_key.public_key(),
        algorithms=[pilot_key_set.ALGORITHM],
        audience=AUDIENCE,
        issuer=ISSUER,
        options={"verify_exp": False, "verify_nbf": False, "verify_iat": False},
    )
    assert claims == {
        "iss": ISSUER,
        "aud": AUDIENCE,
        "serviceUrl": SERVICE_URL,
        "iat": NOW,
        "nbf": NOW,
        "exp": NOW + LIFETIME,
    }, f"the token claims are {claims}"
    headers = pilot_key_set.token_headers(DECLARATION, key, body=BODY, now=NOW)
    assert list(headers) == ["Authorization"], f"the declaration set the headers {list(headers)}"
    assert headers["Authorization"].startswith("Bearer "), "the header value lost its template"
    issued = headers["Authorization"].removeprefix("Bearer ")
    assert _segment(issued, 1) == claims, "the header carries a token with other claims"


def test_a_token_from_another_key_does_not_verify_against_the_run_key() -> None:
    key = pilot_key_set.mint_run_key(DECLARATION["kid"])
    stranger = rsa.generate_private_key(public_exponent=65537, key_size=2048)
    token = pilot_key_set.issue_token(DECLARATION, key, body=BODY, now=NOW)
    assert token.count(".") == 2, f"the issued token {token!r} is not a compact JWS"
    with pytest.raises(jwt.InvalidSignatureError):
        jwt.decode(
            token,
            stranger.public_key(),
            algorithms=[pilot_key_set.ALGORITHM],
            audience=AUDIENCE,
            options={"verify_exp": False, "verify_nbf": False, "verify_iat": False},
        )


@pytest.mark.integration
def test_the_fake_edge_serves_a_run_reply_in_place_of_its_script(edge: FakeEdge) -> None:
    public = rsa.generate_private_key(public_exponent=65537, key_size=2048).public_key()
    document = {"keys": [json.loads(jwt.algorithms.RSAAlgorithm.to_jwk(public))]}
    edge.serve_reply(KEY_SET_HOST, "GET", KEY_SET_PATH, document)
    served = _fetch(KEY_SET_URL)
    assert served == document, f"the edge served {served} in place of the run's reply"
    arrivals = [(hit["host"], hit["method"], hit["path"]) for hit in edge.hits()]
    assert arrivals == [(KEY_SET_HOST, "GET", KEY_SET_PATH)], f"the edge logged {arrivals}"


@pytest.mark.integration
def test_a_send_time_token_verifies_through_the_key_set_the_edge_serves(edge: FakeEdge) -> None:
    keys = pilot_key_set.serve_run_key_sets(
        edge, {"synthetic_first": DECLARATION, "synthetic_second": SECOND_DECLARATION}
    )
    assert sorted(keys) == ["synthetic_first", "synthetic_second"], (
        f"the run minted keys for {sorted(keys)}, not for each declaration"
    )
    assert keys["synthetic_first"].kid == DECLARATION["kid"], "the first key has another id"
    now = int(time.time())
    headers = pilot_key_set.token_headers(DECLARATION, keys["synthetic_first"], body=BODY, now=now)
    token = headers.get("Authorization", "").removeprefix("Bearer ")
    assert token.count(".") == 2, f"the send-time header {headers} carries no token"
    signing = PyJWKClient(KEY_SET_URL, cache_keys=False, timeout=10).get_signing_key_from_jwt(token)
    claims = jwt.decode(
        token, signing.key, algorithms=[pilot_key_set.ALGORITHM], audience=AUDIENCE, issuer=ISSUER
    )
    assert claims["serviceUrl"] == SERVICE_URL, f"the verified token claims {claims}"
    second = _fetch(SECOND_DECLARATION["key_set"])
    assert [entry.get("kid") for entry in second.get("keys", [])] == [SECOND_DECLARATION["kid"]], (
        f"the second declared key set serves {second}"
    )
    arrivals = {hit["host"] for hit in edge.hits()}
    assert arrivals == {KEY_SET_HOST}, f"a key-set fetch reached {arrivals}, not only the edge"
    logged = json.dumps(edge.hits())
    assert token not in logged and "BEGIN" not in logged, "the edge log keeps a token or a key"
