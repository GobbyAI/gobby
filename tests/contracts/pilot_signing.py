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

import base64
import hashlib
import hmac
import re
import secrets
from collections.abc import Mapping
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

from tests.contracts import pilot_policy

KINDS = pilot_policy.SIGNING_KINDS
VECTORS_PATH = Path(__file__).resolve().parent / "signed_header_vectors.json"
# The shared vectors' fixed keys are the SHA-256 digest of this prefix and the vector's label.
VECTOR_KEY_PREFIX = "pilot signed header vector key:"
KEY_BYTES = 32
_PLACEHOLDER = re.compile(r"\{timestamp\}|\{body\}")


@dataclass(frozen=True)
class SignerKey:
    """One signer's key: the half the harness signs with and the half the daemon is given."""

    signing: bytes = field(repr=False)
    daemon_value: str = field(repr=False)


def _key(kind: str, material: bytes) -> SignerKey:
    """An ed25519 key uses ``material`` as its seed and gives the daemon the raw public key in
    hex; any other kind's key is the material's hex text, which the daemon is given as itself."""
    if kind == "ed25519":
        public = (
            Ed25519PrivateKey.from_private_bytes(material)
            .public_key()
            .public_bytes(Encoding.Raw, PublicFormat.Raw)
        )
        return SignerKey(signing=material, daemon_value=public.hex())
    text = material.hex()
    return SignerKey(signing=text.encode(), daemon_value=text)


def vector_key(kind: str, label: str) -> SignerKey:
    """The fixed test key of a shared vector, derived from its label."""
    return _key(kind, hashlib.sha256((VECTOR_KEY_PREFIX + label).encode()).digest())


def generate_keys(declarations: Mapping[str, Mapping[str, Any]]) -> dict[str, SignerKey]:
    """A fresh synthetic key for each declaration, keyed by its block name."""
    return {
        str(entry): _key(str(declaration["kind"]), secrets.token_bytes(KEY_BYTES))
        for entry, declaration in declarations.items()
    }


def daemon_secrets(
    declarations: Mapping[str, Mapping[str, Any]], keys: Mapping[str, SignerKey]
) -> dict[str, str]:
    """Each declaration's daemon secret name mapped to the daemon's half of its key."""
    return {
        str(declaration["secret"]): keys[entry].daemon_value
        for entry, declaration in declarations.items()
    }


def family_declarations(
    families: Mapping[str, Mapping[str, Any]],
) -> dict[str, Mapping[str, Any]]:
    """Every family's signed header declarations by block name; the loader keeps names unique."""
    return {
        str(entry): declaration
        for document in families.values()
        for entry, declaration in document.get("signed_headers", {}).items()
    }


def run_signers(
    families: Mapping[str, Mapping[str, Any]] | None = None,
) -> tuple[dict[str, SignerKey], dict[str, str]]:
    """One run's fresh keys for every declared signed header (the family files on disk when
    ``families`` is None) and the daemon's half of each, by daemon secret name."""
    families = families if families is not None else pilot_policy.load_family_policies()
    declarations = family_declarations(families)
    keys = generate_keys(declarations)
    return keys, daemon_secrets(declarations, keys)


def _message(template: str, *, body: bytes, timestamp: int) -> bytes:
    """``template`` with each ``{timestamp}`` and ``{body}`` substituted in one pass, so a brace
    inside the body is never read as a placeholder."""
    parts: list[bytes] = []
    last = 0
    for match in _PLACEHOLDER.finditer(template):
        parts.append(template[last : match.start()].encode())
        parts.append(body if match.group() == "{body}" else str(timestamp).encode())
        last = match.end()
    parts.append(template[last:].encode())
    return b"".join(parts)


def signed_headers(
    declaration: Mapping[str, Any], key: SignerKey, *, body: bytes, timestamp: int
) -> dict[str, str]:
    """The headers one declaration sets on a request whose wire body is ``body``."""
    kind = declaration["kind"]
    header = str(declaration["header"])
    if kind == "static_token":
        return {header: key.signing.decode()}
    message = _message(str(declaration["signs"]), body=body, timestamp=timestamp)
    if kind == "hmac_sha256":
        raw = hmac.new(key.signing, message, hashlib.sha256).digest()
    elif kind == "ed25519":
        raw = Ed25519PrivateKey.from_private_bytes(key.signing).sign(message)
    else:
        raise ValueError(f"unknown signing kind {kind!r}")
    encoded = raw.hex() if declaration["encoding"] == "hex" else base64.b64encode(raw).decode()
    headers = {header: str(declaration["value"]).replace("{signature}", encoded)}
    stamp = declaration.get("timestamp_header")
    if stamp:
        headers[str(stamp)] = str(timestamp)
    return headers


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
    headers: dict[str, str] = {}
    for entry, declaration in pilot_policy.signed_declarations(families, case, method, path):
        key = keys.get(entry)
        if key is None:
            raise pilot_policy.SendRefusedError(
                f"{case.get('name', '?')}: the run holds no key for the signed header {entry}"
            )
        headers.update(signed_headers(declaration, key, body=body, timestamp=timestamp))
    return headers
