"""The places the secret registry writes in a response, and the keyword-DSN password scans.

Daemon-free. Every secret here is generated at run time.
"""

from __future__ import annotations

import base64
import json
import secrets
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import http_corpus, pilot_scan, recorder_v3_redact
from tests.contracts.recorder_v3_redact import SecretRegistry, placeholder
from tests.fixtures.hub_guard import TEST_HUB_DBNAME, TEST_HUB_USER

KIND = "synthetic_password"


def _values(registry: SecretRegistry) -> set[str]:
    return {entry.value for entry in registry.entries()}


def _keyword_dsn(password: str) -> str:
    return f"user=synthetic password={password} dbname=synthetic host=127.0.0.1 port=1"


def test_capture_registers_a_keyword_dsn_password_and_keeps_the_place() -> None:
    route = "POST /api/synthetic/dsn"
    password = secrets.token_urlsafe(24)
    dsn = _keyword_dsn(password)
    fields = [{"route": route, "pointer": "/body/dsn#password", "kind": KIND}]
    answer = {"status": 200, "headers": {}, "body": {"dsn": dsn}}
    registry = SecretRegistry()
    recorder_v3_redact.capture_response_secrets(
        registry, json.loads(json.dumps(answer)), route=route, fields=fields
    )
    assert password in _values(registry), "a keyword DSN's password is not registered"
    redacted = registry.redact(answer)
    keep = recorder_v3_redact.registry_places(redacted, route=route, fields=fields, confined=[])
    assert "/body/dsn" in keep, "the redacted keyword DSN is not kept from name redaction"
    written = recorder_v3_redact.dsn_password(redacted["body"]["dsn"])
    assert written == placeholder(KIND), "the DSN password is not the placeholder"
    assert "libpq_password" in pilot_scan.text_shapes(dsn), "the scan admits a raw keyword DSN"
    shapes = pilot_scan.text_shapes(json.dumps(redacted))
    assert "libpq_password" not in shapes, "the scan refuses a keyword DSN holding a placeholder"


def test_the_password_scan_refuses_raw_text_joined_to_a_placeholder() -> None:
    tail = secrets.token_urlsafe(24)
    joined = _keyword_dsn(f"{placeholder(KIND)}{tail}")
    assert "libpq_password" in pilot_scan.text_shapes(joined), (
        "the scan admits a raw password written after a placeholder"
    )
    for whole in (_keyword_dsn(placeholder(KIND)), f"password={placeholder(KIND)}"):
        assert "libpq_password" not in pilot_scan.text_shapes(whole), (
            "the scan refuses a password that is exactly its placeholder"
        )
    encoded = json.dumps(json.dumps({"dsn": f"password={placeholder(KIND)}"}))
    assert "libpq_password" not in pilot_scan.text_shapes(encoded), (
        "the scan refuses a placeholder password closed by an escaped quote"
    )


def _quoted_raw_passwords() -> tuple[str, str, str]:
    """A single-quoted raw password with a space, a double-quoted one, and a quoted tail."""
    return (
        f"'{secrets.token_urlsafe(12)} {secrets.token_urlsafe(12)}'",
        f'"{secrets.token_urlsafe(24)}"',
        f"'{placeholder(KIND)}{secrets.token_urlsafe(24)}'",
    )


def _placeholder_passwords() -> tuple[str, str, str]:
    """The placeholder bare, single-quoted and double-quoted."""
    return (placeholder(KIND), f"'{placeholder(KIND)}'", f'"{placeholder(KIND)}"')


def test_the_keyword_dsn_password_scan_refuses_a_quoted_raw_password() -> None:
    for raw in _quoted_raw_passwords():
        assert "libpq_password" in pilot_scan.text_shapes(_keyword_dsn(raw)), (
            "the scan admits a quoted raw keyword-DSN password"
        )
    for whole in _placeholder_passwords():
        for text in (_keyword_dsn(whole), f"password={whole}"):
            assert "libpq_password" not in pilot_scan.text_shapes(text), (
                "the scan refuses a keyword-DSN password that is exactly one placeholder"
            )


def test_the_encoded_keyword_dsn_password_scan_refuses_a_quoted_raw_password() -> None:
    for raw in _quoted_raw_passwords():
        text = f"dsn=user%3dsynthetic%20password%3d{raw}"
        assert "encoded_libpq_password" in pilot_scan.text_shapes(text), (
            "the scan admits a quoted raw encoded keyword-DSN password"
        )
    for whole in _placeholder_passwords():
        for text in (f"password%3d{whole}", f"dsn=password%3d{whole}&next=1"):
            assert "encoded_libpq_password" not in pilot_scan.text_shapes(text), (
                "the scan refuses an encoded keyword-DSN password that is exactly one placeholder"
            )


def _joined_raw_tails(raw: str) -> tuple[str, ...]:
    """Raw text joined to a bare placeholder by a quote, an escaped quote or an ampersand."""
    return (f"'{raw}'", f'"{raw}"', f'\\"{raw}\\"', f"',{raw}", f"']{raw}", f'":{raw}', f"&{raw}")


def test_the_password_scan_refuses_raw_text_joined_to_a_placeholder_by_a_quote_or_ampersand() -> (
    None
):
    raw = secrets.token_urlsafe(24)
    for tail in _joined_raw_tails(raw):
        assert "libpq_password" in pilot_scan.text_shapes(f"password={placeholder(KIND)}{tail}"), (
            "the scan admits raw text joined to a placeholder"
        )
    encoded = "%40redacted%3a" + KIND + "%40"
    plain_tails = _joined_raw_tails(raw)[:-1]
    for tail in (*plain_tails, f"%27{raw}%27", f"%22{raw}%22", f"%27,{raw}", f"%22}}{raw}"):
        assert "encoded_libpq_password" in pilot_scan.text_shapes(f"password%3d{encoded}{tail}"), (
            "the scan admits raw text joined to an encoded placeholder"
        )
    closed = json.dumps({"dsn": f"password={placeholder(KIND)}", "next": 1})
    assert "libpq_password" not in pilot_scan.text_shapes(closed), (
        "the scan refuses a placeholder password closed by its JSON string"
    )
    query = json.dumps({"query": f"dsn=password%3d{encoded}&next=1"})
    assert "encoded_libpq_password" not in pilot_scan.text_shapes(query), (
        "the scan refuses an encoded placeholder password ended by its parameter"
    )


def test_the_password_scan_refuses_a_placeholder_shape_holding_uppercase_text() -> None:
    raw = f"Raw{secrets.token_hex(12)}"
    assert "libpq_password" in pilot_scan.text_shapes(f"password=@redacted:{raw}@"), (
        "the scan admits uppercase raw text written in the placeholder shape"
    )
    assert "encoded_libpq_password" in pilot_scan.text_shapes(
        f"password%3d%40redacted%3a{raw}%40"
    ), "the scan admits uppercase raw text written in the encoded placeholder shape"
    assert "encoded_libpq_password" not in pilot_scan.text_shapes(
        f"password%3D%40redacted%3A{KIND}%40"
    ), "the scan refuses an encoded placeholder whose percent escapes are uppercase"


def test_the_password_scan_reads_whitespace_before_the_equals_sign() -> None:
    raw = secrets.token_urlsafe(24)
    for text in (f"password = {raw}", f"user=synthetic password\t={raw}"):
        assert "libpq_password" in pilot_scan.text_shapes(text), (
            "the scan admits a password whose key has whitespace before the equals sign"
        )
    assert "encoded_libpq_password" in pilot_scan.text_shapes(f"password%20%3d{raw}"), (
        "the scan admits an encoded password whose key has whitespace before the equals sign"
    )
    assert "libpq_password" not in pilot_scan.text_shapes(f"password = {placeholder(KIND)}"), (
        "the scan refuses a spaced key whose password is exactly one placeholder"
    )


def test_the_password_scan_refuses_a_value_that_opens_with_a_quote_and_json_structure() -> None:
    raw = secrets.token_urlsafe(24)
    for opening in ('",', '"}', '"]', '\\",', '" '):
        assert "libpq_password" in pilot_scan.text_shapes(f"password={opening}{raw}"), (
            "the scan admits a raw password that opens with a quote"
        )
        assert "encoded_libpq_password" in pilot_scan.text_shapes(f"password%3d{opening}{raw}"), (
            "the scan admits a raw encoded password that opens with a quote"
        )


def test_an_empty_declared_place_is_kept_from_name_redaction() -> None:
    route = "POST /api/synthetic/empty"
    fields = [{"route": route, "pointer": "/body/password", "kind": KIND}]
    answer = {"status": 200, "headers": {}, "body": {"password": ""}}
    registry = SecretRegistry()
    recorder_v3_redact.capture_response_secrets(registry, answer, route=route, fields=fields)
    keep = recorder_v3_redact.registry_places(answer, route=route, fields=fields, confined=[])
    assert "/body/password" in keep, "an empty declared place is name redacted"
    assert http_corpus.redact_secrets(answer, keep)["body"]["password"] == "", (
        "an empty declared place does not stay empty"
    )


DSN_VECTORS = json.loads(
    (Path(__file__).resolve().parent / "dsn_password_vectors.json").read_text()
)


def _filled(template: str, tokens: dict[str, str]) -> str:
    for name, token in tokens.items():
        template = template.replace(f"{{{name}}}", token)
    return template


@pytest.mark.parametrize("vector", DSN_VECTORS["vectors"], ids=lambda vector: vector["id"])
def test_a_dsn_password_is_captured_behind_any_leading_scheme(vector: dict[str, Any]) -> None:
    tokens = {name: secrets.token_hex(16) for name in "abc"}
    dsn = _filled(vector["dsn"], tokens)
    expected = None if vector["password"] is None else _filled(vector["password"], tokens)
    assert recorder_v3_redact.dsn_password(dsn) == expected, (
        f"{vector['id']}: the DSN password is not captured"
    )


@pytest.mark.parametrize(
    "vector",
    [vector for vector in DSN_VECTORS["vectors"] if vector["password"] is not None],
    ids=lambda vector: vector["id"],
)
def test_an_echo_of_a_dsn_password_is_redacted(vector: dict[str, Any]) -> None:
    route = "POST /api/synthetic/dsn"
    tokens = {name: secrets.token_hex(16) for name in "abc"}
    password = _filled(vector["password"], tokens)
    fields = [{"route": route, "pointer": "/body/dsn#password", "kind": KIND}]
    body = {"dsn": _filled(vector["dsn"], tokens), "echo": f"seen {password}"}
    answer = {"status": 200, "headers": {}, "body": body}
    registry = SecretRegistry()
    recorder_v3_redact.capture_response_secrets(registry, answer, route=route, fields=fields)
    assert password in _values(registry), f"{vector['id']}: the DSN password is not registered"
    redacted = registry.redact(answer)
    assert redacted["body"]["echo"] == f"seen {placeholder(KIND)}", (
        f"{vector['id']}: an echo of the DSN password is not redacted"
    )
    assert recorder_v3_redact.dsn_password(redacted["body"]["dsn"]) == placeholder(KIND), (
        f"{vector['id']}: the DSN password is not written as its placeholder"
    )


@pytest.mark.parametrize("port", [60892, 60893, 60894, 60895, 60896, 60897, 60898, 60899, 60900])
def test_the_scan_forms_cover_each_test_hub_base_url(port: int) -> None:
    user = TEST_HUB_USER
    base = f"postgresql://{user}:{user}@127.0.0.1:{port}/{TEST_HUB_DBNAME}".encode()
    forms = set(pilot_scan.hub_password_forms())
    for encoded in (base64.b64encode(base), base64.urlsafe_b64encode(base)):
        text = encoded.decode()
        missing = {text, text.rstrip("=")} - forms
        assert not missing, f"the scan has no base64 form of the hub base URL on {port}"
