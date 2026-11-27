"""Send-time signed headers: a family file declares them, the sender computes them on the wire.

A family policy file's ``signed_headers`` block maps a block name to one declaration: the
``route`` it signs (``METHOD /path``), the ``header`` it sets, the signature ``kind``
(``hmac_sha256``, ``ed25519`` or ``static_token``), what is signed (``signs``, a template over
``{timestamp}`` and ``{body}``, the exact wire bytes), the header ``value`` template over
``{signature}`` with its ``encoding`` (``hex`` or ``base64``), an optional ``timestamp_header``,
and the daemon ``secret`` that receives the daemon's half of the key.

Each recording run generates fresh synthetic keys and hands the daemon its half through its own
startup secrets; the harness keeps the signing half. The signed headers are added to the
materialized request just before it leaves, so no key or signature is written to a case,
template or log. The send policy admits a signed header only on the route and for the family
that declares it. The Rust self-replay computes the same headers; the shared vectors in
``signed_header_vectors.json`` pin both with fixed test keys derived from a label.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Any

KINDS = ("hmac_sha256", "ed25519", "static_token")
VECTORS_PATH = Path(__file__).resolve().parent / "signed_header_vectors.json"


@dataclass(frozen=True)
class SignerKey:
    """One signer's key: the half the harness signs with and the half the daemon is given."""

    signing: bytes
    daemon_value: str


def vector_key(kind: str, label: str) -> SignerKey:
    """The fixed test key of a shared vector, derived from its label."""
    return SignerKey(signing=b"", daemon_value="")


def generate_keys(declarations: Mapping[str, Mapping[str, Any]]) -> dict[str, SignerKey]:
    """A fresh synthetic key for each declaration, keyed by its block name."""
    return {}


def daemon_secrets(
    declarations: Mapping[str, Mapping[str, Any]], keys: Mapping[str, SignerKey]
) -> dict[str, str]:
    """Each declaration's daemon secret name mapped to the daemon's half of its key."""
    return {}


def signed_headers(
    declaration: Mapping[str, Any], key: SignerKey, *, body: bytes, timestamp: int
) -> dict[str, str]:
    """The headers one declaration sets on a request whose wire body is ``body``."""
    return {}


def send_time_headers(
    families: Mapping[str, Mapping[str, Any]],
    case: Mapping[str, Any],
    *,
    method: str,
    path: str,
    body: bytes,
    timestamp: int,
    keys: Mapping[str, SignerKey],
) -> dict[str, str]:
    """The signed headers the case's own family declares for ``method path``."""
    return {}
