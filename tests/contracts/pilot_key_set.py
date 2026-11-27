"""Send-time issued tokens checked against a key set the provider edge serves for one run.

A token declaration names the header it sets and the ``value`` template that holds ``{token}``,
the ``key_set`` URL the daemon fetches its verification keys from, the key id (``kid``), the
``claims`` the token always carries, the ``body_claims`` it copies from the wire body (claim name
to JSON pointer) and the token's ``lifetime_seconds``.

Each recording run mints a fresh RSA key pair for every declaration. The provider edge serves the
public half as the key set at the declared URL, so the daemon's own key-set fetch, routed through
the edge by its startup environment, reaches no real host. The harness keeps the private half in
memory and issues each token just before the request leaves, over the request's wire body. No
key or token is written to a case, template or log; a committed case holds only a placeholder.
"""

from __future__ import annotations

import json
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any, Protocol
from urllib.parse import urlsplit

import jwt
from cryptography.hazmat.primitives.asymmetric import rsa

from tests.contracts.comms.fake_edge import at_pointer

ALGORITHM = "RS256"
PUBLIC_EXPONENT = 65537
KEY_BITS = 2048


@dataclass(frozen=True)
class RunKey:
    """One declaration's key pair for one run; the private half never leaves the harness."""

    kid: str
    private_key: rsa.RSAPrivateKey = field(repr=False)


class KeySetEdge(Protocol):
    """An edge that answers one host, method and path with a body set for this run."""

    def serve_reply(self, host: str, method: str, path: str, body: Any) -> None: ...


def mint_run_key(kid: str) -> RunKey:
    """A fresh key pair for one run under the key id ``kid``."""
    return RunKey(
        kid=kid,
        private_key=rsa.generate_private_key(public_exponent=PUBLIC_EXPONENT, key_size=KEY_BITS),
    )


def key_set(keys: Sequence[RunKey]) -> dict[str, Any]:
    """The key-set document that publishes the public half of each run key."""
    published: list[dict[str, Any]] = []
    for key in keys:
        public = json.loads(jwt.algorithms.RSAAlgorithm.to_jwk(key.private_key.public_key()))
        published.append(
            {
                "kty": public["kty"],
                "use": "sig",
                "alg": ALGORITHM,
                "kid": key.kid,
                "n": public["n"],
                "e": public["e"],
            }
        )
    return {"keys": published}


def issue_token(declaration: Mapping[str, Any], key: RunKey, *, body: bytes, now: int) -> str:
    """The token one declaration issues over the wire body ``body`` at the instant ``now``."""
    claims: dict[str, Any] = dict(declaration.get("claims", {}))
    body_claims: Mapping[str, str] = declaration.get("body_claims", {})
    if body_claims:
        document = json.loads(body)
        for name, pointer in body_claims.items():
            value = at_pointer(document, pointer)
            if value is None:
                raise ValueError(f"the wire body holds nothing at {pointer!r} for claim {name!r}")
            claims[name] = value
    lifetime = int(declaration["lifetime_seconds"])
    claims |= {"iat": now, "nbf": now, "exp": now + lifetime}
    return jwt.encode(claims, key.private_key, algorithm=ALGORITHM, headers={"kid": key.kid})


def token_headers(
    declaration: Mapping[str, Any], key: RunKey, *, body: bytes, now: int
) -> dict[str, str]:
    """The header one declaration sets, its value template filled with the issued token."""
    token = issue_token(declaration, key, body=body, now=now)
    return {str(declaration["header"]): str(declaration["value"]).replace("{token}", token)}


def serve_run_key_sets(
    edge: KeySetEdge, declarations: Mapping[str, Mapping[str, Any]]
) -> dict[str, RunKey]:
    """Mint one run's key for each declaration, by block name, and have ``edge`` serve each key
    set at its declared URL. Return the keys the run's sender issues tokens with."""
    keys: dict[str, RunKey] = {}
    by_url: dict[str, list[RunKey]] = {}
    for name, declaration in declarations.items():
        key = mint_run_key(str(declaration["kid"]))
        keys[name] = key
        by_url.setdefault(str(declaration["key_set"]), []).append(key)
    for url, url_keys in by_url.items():
        parts = urlsplit(url)
        if parts.scheme != "https" or not parts.hostname:
            raise ValueError(f"the key set URL {url!r} is not an https URL with a host")
        edge.serve_reply(parts.hostname, "GET", parts.path or "/", key_set(url_keys))
    return keys
