"""The places the secret registry writes in a response, and the keyword-DSN password scan.

Daemon-free. Every secret here is generated at run time.
"""

from __future__ import annotations

import json
import secrets

from tests.contracts import http_corpus, pilot_scan, recorder_v3_redact
from tests.contracts.recorder_v3_redact import SecretRegistry, placeholder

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
