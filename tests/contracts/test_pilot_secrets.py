"""The secret registry and its seeding, secret lengths, the writer, the scan scope, and the
disposition table with its loader's refusals.

Every secret here is generated at run time. Schema checks read ``information_schema`` of a
per-run database on the isolated test hub, migrated by the checkout's own schema build.
"""

from __future__ import annotations

import ast
import base64
import json
import re
import secrets
import shutil
import subprocess
from collections.abc import Iterator, Mapping, Sequence
from contextlib import contextmanager
from dataclasses import dataclass
from datetime import UTC, datetime
from pathlib import Path
from typing import Any
from urllib.parse import quote, quote_plus, urlsplit

import httpx
import pytest

from tests.contracts import (
    http_corpus,
    pilot_policy,
    pilot_replay,
    pilot_scan,
    pilot_writer,
    recorder_v3,
    recorder_v3_credentials,
    recorder_v3_redact,
    secret_dispositions,
)
from tests.contracts.normalizers_v3 import Window
from tests.contracts.pilot_replay import RecordedCase, RecordHooks
from tests.contracts.pilot_writer import WriteRefusedError
from tests.contracts.recorder_daemon_v3 import RecorderDaemon, _apply_schema
from tests.contracts.recorder_v3_credentials import (
    BARE_CREDENTIALS,
    CREDENTIAL_KINDS,
    INVALID_FORMS,
    VALUELESS,
    RecipeContext,
)
from tests.contracts.recorder_v3_redact import (
    MIN_SECRET_CHARS,
    ConfinedFieldMismatchError,
    SecretRegistry,
    SecretTooShortError,
    placeholder,
)
from tests.contracts.secret_dispositions import RULES, SELECTING_RULES, DispositionError
from tests.fixtures.hub_guard import TEST_HUB_PORT, TEST_HUB_USER

CONTRACTS = Path(__file__).resolve().parent
REPO_ROOT = CONTRACTS.parents[1]
MIGRATION = REPO_ROOT / "crates/gcore/assets/schema/migrations/482_query_readonly_role.sql"
SEAL_VECTOR = REPO_ROOT / "crates/gruntime/tests/fixtures/secret_seal_vector.json"
WINDOW = Window(start=datetime(2026, 3, 1, tzinfo=UTC), end=datetime(2026, 3, 2, tzinfo=UTC))
EXPECTED_TARGETS = {
    CONTRACTS / "v3",
    CONTRACTS / "gateway",
    CONTRACTS / "comms" / "edge",
    CONTRACTS / "realdata",
    CONTRACTS / "v3_pins",
    CONTRACTS / "secret_dispositions.json",
    CONTRACTS / "pilot_policy.json",
    CONTRACTS / "pilot_normalizer_vectors.json",
}
EXPLICIT_SHOWS = {
    ("public", "config_store", "is_secret"),
    ("gobby_agent_auth", "principal_bindings", "credential_generation"),
    ("gobby_agent_auth", "principal_audit_events", "credential_generation"),
}
PRESENCE_COLUMNS = {
    ("public", "tasks", "closed_commit_sha"),
    ("public", "task_comments", "author"),
    ("public", "task_lifecycle_events", "by_actor"),
}
NON_TEXT_TYPES = (
    "uuid",
    "smallint",
    "integer",
    "bigint",
    "boolean",
    "date",
    "numeric",
    "timestamp with time zone",
    "timestamp without time zone",
)


def _run_url() -> str:
    """A run database URL on the isolated hub, built from the guard's constants."""
    return (
        f"postgresql://{TEST_HUB_USER}:{TEST_HUB_USER}@127.0.0.1:{TEST_HUB_PORT}/"
        f"gobby_harness_1_{secrets.token_hex(6)}"
    )


def _values(registry: SecretRegistry) -> set[str]:
    return {entry.value for entry in registry.entries()}


def test_response_secret_fields_enter_registry_before_normalization() -> None:
    token = secrets.token_urlsafe(32)
    cookie = secrets.token_hex(32)
    response = httpx.Response(
        200,
        headers={"Set-Cookie": f"gobby_session={cookie}; Path=/"},
        json={"url": f"http://127.0.0.1:1/sign-in?token={token}", "token": token},
    )
    fields = [
        {"route": "POST /api/auth/sign-in-link", "pointer": "/token", "kind": "sign_in_token"},
        {"route": "POST /api/auth/sign-in-link", "header": "set-cookie", "kind": "cookie"},
    ]
    registry = SecretRegistry()
    recorder_v3_redact.capture_response_secrets(
        registry, response, route="POST /api/auth/sign-in-link", fields=fields
    )
    # Each check is computed before its assert, so a failure prints no generated value.
    token_registered, cookie_registered = token in _values(registry), cookie in _values(registry)
    assert token_registered, "a declared response field is not registered"
    assert cookie_registered, "a Set-Cookie value is not registered"
    survives = token in json.dumps(registry.redact(response.json()))
    assert not survives, "the captured value survives redaction"


HANDSHAKE_ROUTE = "POST /api/runtime/handshake"
SYNTHETIC_DSN_USER = "synthetic_role"
SYNTHETIC_DSN_HOST = "127.0.0.1:1"
SYNTHETIC_DSN_DATABASE = "/synthetic_db"
SYNTHETIC_ECHO = "synthetic_unlisted_copy"
KEY_MATERIAL_LEAVES = ("managed_api_token", "managed_signing_key", "grant_signing_secret")
GRANT_FILE_LEAVES = {
    "managed_api_token",
    "signature",
    "payload_checksum",
    "capabilities.postgres.dsn#password",
    "capabilities.falkordb.password",
    "capabilities.qdrant.api_key",
}
PLACEHOLDER_KIND = re.compile(r"[a-z0-9_]+")


def _policy_fields() -> list[Mapping[str, Any]]:
    fields: list[Mapping[str, Any]] = pilot_policy.load_policy()["RESPONSE_SECRET_FIELDS"]
    return fields


def _dsn(password: str) -> str:
    return (
        f"postgresql://{SYNTHETIC_DSN_USER}:{quote(password, safe='')}@{SYNTHETIC_DSN_HOST}"
        f"{SYNTHETIC_DSN_DATABASE}"
    )


def _keeps_dsn_shape(dsn: Any) -> bool:
    """The DSN keeps its user, host and database, and its password is exactly a placeholder."""
    if not isinstance(dsn, str):
        return False
    parts = urlsplit(dsn)
    return (
        parts.scheme == "postgresql"
        and parts.username == SYNTHETIC_DSN_USER
        and dsn.endswith(f"@{SYNTHETIC_DSN_HOST}{SYNTHETIC_DSN_DATABASE}")
        and parts.password is not None
        and re.fullmatch(r"@redacted:[a-z0-9_]+@", parts.password) is not None
    )


def _surviving_labels(text: str, values: Mapping[str, str]) -> list[str]:
    return [label for label, value in values.items() if value in text]


def test_handshake_grant_secrets_are_declared_response_fields() -> None:
    password = f"{secrets.token_urlsafe(18)}/{secrets.token_urlsafe(18)}"
    values = {
        "grant signature": secrets.token_hex(32),
        "grant payload_checksum": secrets.token_hex(32),
        "postgres dsn password": password,
        "falkordb password": secrets.token_urlsafe(32),
        "qdrant api_key": secrets.token_urlsafe(32),
    }
    grant = {
        "signature": values["grant signature"],
        "payload_checksum": values["grant payload_checksum"],
        "capabilities": {
            "postgres": {"mode": "direct", "dsn": _dsn(password)},
            "falkordb": {"mode": "direct", "password": values["falkordb password"]},
            "qdrant": {"mode": "direct", "api_key": values["qdrant api_key"]},
        },
    }
    echo = " ".join(values.values())
    answer = {"status": 200, "headers": {}, "body": {"grant": grant, SYNTHETIC_ECHO: echo}}
    registry = SecretRegistry()
    recorder_v3_redact.capture_response_secrets(
        registry, json.loads(json.dumps(answer)), route=HANDSHAKE_ROUTE, fields=_policy_fields()
    )
    redacted = registry.redact(answer)
    # Each check is computed before its assert, so a failure prints labels, never values.
    leaks = _surviving_labels(json.dumps(redacted), values)
    whole_dsn = _dsn(password) in _values(registry)
    public = sorted({"direct", SYNTHETIC_DSN_USER} & _values(registry))
    shaped = _keeps_dsn_shape(redacted["body"]["grant"]["capabilities"]["postgres"]["dsn"])
    assert not leaks, f"the declared handshake fields leave these grant secrets raw: {leaks}"
    assert not whole_dsn, "the whole capability DSN is registered, not its password component"
    assert not public, f"non-secret grant leaves are registered: {public}"
    assert shaped, "the recorded DSN does not keep its shape with a placeholder as its password"


def test_capture_registers_a_url_password_component() -> None:
    route = "POST /api/synthetic/dsn"
    password = f"{secrets.token_urlsafe(18)}+{secrets.token_urlsafe(18)}"
    fields = [{"route": route, "pointer": "/body/dsn#password", "kind": "synthetic_password"}]
    answer = {"status": 200, "headers": {}, "body": {"dsn": _dsn(password), "echo": password}}
    registry = SecretRegistry()
    recorder_v3_redact.capture_response_secrets(
        registry, json.loads(json.dumps(answer)), route=route, fields=fields
    )
    redacted = registry.redact(answer)
    registered = password in _values(registry)
    whole_dsn = _dsn(password) in _values(registry)
    echo_redacted = redacted["body"]["echo"] == placeholder("synthetic_password")
    shaped = _keeps_dsn_shape(redacted["body"]["dsn"])
    assert registered, "a URL password selector does not register the decoded password component"
    assert not whole_dsn, "a URL password selector registers the whole URL"
    assert echo_redacted, "the bare password is not redacted outside its URL"
    assert shaped, "the redacted URL does not keep its shape with a placeholder as its password"


def test_capture_registers_a_keyword_dsn_password_and_keeps_the_place() -> None:
    route = "POST /api/synthetic/dsn"
    password = secrets.token_urlsafe(24)
    dsn = f"user=synthetic password={password} dbname=synthetic host=127.0.0.1 port=1"
    fields = [{"route": route, "pointer": "/body/dsn#password", "kind": "synthetic_password"}]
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
    assert written == placeholder("synthetic_password"), "the DSN password is not the placeholder"
    assert "libpq_password" in pilot_scan.text_shapes(dsn), "the scan admits a raw keyword DSN"
    shapes = pilot_scan.text_shapes(json.dumps(redacted))
    assert "libpq_password" not in shapes, "the scan refuses a keyword DSN holding a placeholder"


def test_an_empty_declared_place_is_kept_from_name_redaction() -> None:
    route = "POST /api/synthetic/empty"
    fields = [{"route": route, "pointer": "/body/password", "kind": "synthetic_password"}]
    answer = {"status": 200, "headers": {}, "body": {"password": ""}}
    registry = SecretRegistry()
    recorder_v3_redact.capture_response_secrets(registry, answer, route=route, fields=fields)
    keep = recorder_v3_redact.registry_places(answer, route=route, fields=fields, confined=[])
    assert "/body/password" in keep, "an empty declared place is name redacted"
    assert http_corpus.redact_secrets(answer, keep)["body"]["password"] == "", (
        "an empty declared place does not stay empty"
    )


DSN_POINTER = "/body/grant/capabilities/postgres/dsn"
SECRET_NAMED_UNDECLARED = "token"
UNDECLARED_LABEL = "undeclared secret-named field"
CONFINED_KIND = "deployment_token"


def _at(document: Any, pointer: str) -> Any:
    node = document
    for token in pointer.lstrip("/").split("/"):
        node = node.get(token) if isinstance(node, Mapping) else None
    return node


def _place(document: dict[str, Any], pointer: str, value: Any) -> None:
    """Set ``value`` at ``pointer``, making each missing object on the way."""
    tokens = pointer.lstrip("/").split("/")
    node = document
    for token in tokens[:-1]:
        node = node.setdefault(token, {})
    node[tokens[-1]] = value


def _confined_fields() -> list[Mapping[str, Any]]:
    fields: list[Mapping[str, Any]] = pilot_policy.load_policy()["CONFINED_FIELDS"]
    return fields


def _confined_places() -> list[str]:
    return [
        str(place)
        for field in _confined_fields()
        if field.get("kind") == CONFINED_KIND
        for place in field.get("places", [])
    ]


def _handshake_case() -> dict[str, Any]:
    method, _, path = HANDSHAKE_ROUTE.partition(" ")
    return {
        "schema_version": 3,
        "name": "synthetic_handshake_ok",
        "kind": "http",
        "family": "synthetic",
        "backend": "up",
        "credential": "operator",
        "request": {"method": method, "path": path, "query": {}, "headers": {}, "body": {}},
        "mask": [],
    }


@contextmanager
def _recorder_sender(
    tmp_path: Path, registry: SecretRegistry, body: Mapping[str, Any]
) -> Iterator[recorder_v3._CaseSender]:
    """The recorder's own http send to a stub that answers ``body``, as the pipeline drives it."""
    transport = httpx.MockTransport(lambda _request: httpx.Response(200, json=dict(body)))
    with httpx.Client(base_url="http://127.0.0.1:1", transport=transport) as client:

        def deliver(sent: Mapping[str, Any]) -> Any:
            return recorder_v3._send("http", sent, client, None, operator={}, scratch=tmp_path)

        yield recorder_v3._CaseSender(run_home=tmp_path, registry=registry, deliver=deliver)


def _collected(
    case: Mapping[str, Any], sender: Any, fields: Sequence[Mapping[str, Any]]
) -> tuple[Any, Exception | None]:
    """The pipeline's recorded answer, or the refusal it raised; a refusal names no value."""
    try:
        collected = pilot_replay.collect_redact_normalize(
            case, daemon=sender, after_pass_observation=None, response_secret_fields=fields
        )
    except (SecretTooShortError, ConfinedFieldMismatchError) as error:
        return None, error
    return collected.response, None


def _replay_refusal(
    case: Mapping[str, Any], sender: Any, fields: Sequence[Mapping[str, Any]]
) -> str | None:
    try:
        pilot_replay.replay_case(case, daemon=sender, response_secret_fields=fields)
    except pilot_replay.ReplayMismatchError as error:
        return str(error)
    return None


def test_declared_response_fields_are_captured_before_name_redaction(tmp_path: Path) -> None:
    password = f"{secrets.token_urlsafe(18)}/{secrets.token_urlsafe(18)}"
    values = {
        "grant signature": secrets.token_hex(32),
        "grant payload_checksum": secrets.token_hex(32),
        "postgres dsn password": password,
        "falkordb password": secrets.token_urlsafe(32),
        "qdrant api_key": secrets.token_urlsafe(32),
        UNDECLARED_LABEL: secrets.token_urlsafe(32),
    }
    grant = {
        "signature": values["grant signature"],
        "payload_checksum": values["grant payload_checksum"],
        "capabilities": {
            "postgres": {"mode": "direct", "dsn": _dsn(password)},
            "falkordb": {"mode": "direct", "password": values["falkordb password"]},
            "qdrant": {"mode": "direct", "api_key": values["qdrant api_key"]},
        },
    }
    # The undeclared value is never registered, so it is echoed nowhere: a raw copy would be a
    # secret shape that replay refuses, which is the scan working, not the order under test.
    registered = {label: value for label, value in values.items() if label != UNDECLARED_LABEL}
    body = {
        "grant": grant,
        SYNTHETIC_ECHO: " ".join(registered.values()),
        SECRET_NAMED_UNDECLARED: values[UNDECLARED_LABEL],
    }
    fields = _policy_fields()
    declared = {
        str(field["pointer"]): str(field["kind"])
        for field in fields
        if field.get("route") == HANDSHAKE_ROUTE and "#" not in str(field.get("pointer", ""))
    }
    assert declared, "no plain pointer is declared for the handshake route"
    case = _handshake_case()
    registry = SecretRegistry()
    with _recorder_sender(tmp_path, registry, body) as sender:
        control, control_error = _collected(case, sender, ())
        response, error = _collected(case, sender, fields)
        recorded = {**case, "response": response}
        refusal = None if error is not None else _replay_refusal(recorded, sender, fields)
    # Each check is computed before its assert, so a failure prints pointers and labels only.
    named = control_error is None and all(
        _at(control, pointer) == http_corpus.SECRET for pointer in declared
    )
    assert named, "with no declared field a secret-named grant field is not name redacted"
    assert error is None, f"a declared field reached the registry after name redaction: {error}"
    wrong = sorted(
        pointer for pointer, kind in declared.items() if _at(response, pointer) != placeholder(kind)
    )
    shaped = _keeps_dsn_shape(_at(response, DSN_POINTER))
    leaks = _surviving_labels(json.dumps(response), values)
    undeclared = _at(response, f"/body/{SECRET_NAMED_UNDECLARED}") == http_corpus.SECRET
    assert not wrong, f"declared fields not recorded as their registry placeholder: {wrong}"
    assert shaped, "the recorded DSN does not keep its shape with a placeholder as its password"
    assert not leaks, f"the recorded answer leaves these values raw: {leaks}"
    assert undeclared, "a secret-named field that no declared field selects is not name redacted"
    assert refusal is None, f"the recorded answer does not replay: {refusal}"


def test_confined_places_are_written_as_the_redacted_form(tmp_path: Path) -> None:
    places = _confined_places()
    assert places and all(place.startswith("/body/") for place in places), (
        "the confined value has no listed place in the answer body"
    )
    confined = secrets.token_hex(8)
    answer: dict[str, Any] = {"body": {"status": "ok"}}
    for place in places:
        _place(answer, place, confined)
    case = _handshake_case()
    registry = SecretRegistry()
    registry.confine(confined, CONFINED_KIND)
    with _recorder_sender(tmp_path, registry, answer["body"]) as sender:
        response, error = _collected(case, sender, _policy_fields())
        recorded = {**case, "response": response}
        refusal = None if error is not None else _replay_refusal(recorded, sender, _policy_fields())
    assert error is None, f"the confined answer is refused: {error}"
    wrong = sorted(place for place in places if _at(response, place) != placeholder(CONFINED_KIND))
    text = json.dumps(response)
    survives, hits = confined in text, registry.remaining_hits(text)
    assert not wrong, f"confined places not written as the registry's redacted form: {wrong}"
    assert not survives, "the confined value survives in the recorded answer"
    assert hits == [], f"the recorded answer still holds {hits}"
    assert refusal is None, f"the recorded answer does not replay: {refusal}"


def test_confined_redaction_writes_listed_places_and_refuses_another_value() -> None:
    fields, places = _confined_fields(), _confined_places()
    assert places, "the confined value has no listed place"
    confined = secrets.token_hex(8)
    registry = SecretRegistry()
    registry.confine(confined, CONFINED_KIND)
    answer: dict[str, Any] = {"status": 200, "headers": {}, "body": {SYNTHETIC_ECHO: confined}}
    for place in places:
        _place(answer, place, confined)
    original = json.loads(json.dumps(answer))
    redacted = registry.redact_confined(answer, fields)
    wrong = sorted(place for place in places if _at(redacted, place) != placeholder(CONFINED_KIND))
    assert not wrong, f"listed confined places not written as the placeholder: {wrong}"
    kept = _at(redacted, f"/body/{SYNTHETIC_ECHO}") == confined
    hits = registry.remaining_hits(json.dumps(redacted))
    assert kept and hits == [CONFINED_KIND], "the value outside its places is not left to refuse"
    unchanged = answer == original
    assert unchanged, "the confined redaction changed its input"
    for empty in (None, ""):
        blank: dict[str, Any] = {"status": 200, "headers": {}, "body": {}}
        for place in places:
            _place(blank, place, empty)
        assert registry.redact_confined(blank, fields) == blank, f"a {empty!r} place is rewritten"
    other: dict[str, Any] = {"status": 200, "headers": {}, "body": {}}
    printed = [confined]
    for place in places:
        printed.append(secrets.token_hex(8))
        _place(other, place, printed[-1])
    try:
        registry.redact_confined(other, fields)
    except ConfinedFieldMismatchError as refused:
        message: str | None = str(refused)
    else:
        message = None
    assert message is not None, "a listed place holding another value is not refused"
    assert not any(value in message for value in printed), "the refusal prints a value"


def test_key_material_leaves_are_captured_on_any_route() -> None:
    values = {leaf: secrets.token_urlsafe(32) for leaf in KEY_MATERIAL_LEAVES}
    body = {
        "managed_api_token": values["managed_api_token"],
        "nested": [{"managed_signing_key": values["managed_signing_key"]}],
        "deeper": {"inner": {"grant_signing_secret": values["grant_signing_secret"]}},
    }
    answer = {"status": 200, "headers": {}, "body": body}
    registry = SecretRegistry()
    for route in (HANDSHAKE_ROUTE, "POST /api/synthetic/unlisted"):
        recorder_v3_redact.capture_response_secrets(
            registry, json.loads(json.dumps(answer)), route=route, fields=_policy_fields()
        )
    missing = sorted(leaf for leaf, value in values.items() if value not in _values(registry))
    assert not missing, (
        f"key material leaves not captured wherever a response carries them: {missing}"
    )


def test_pipeline_token_and_minted_api_key_are_declared_response_fields() -> None:
    answers = {
        "pipeline run token": ("POST /api/pipelines/run", "token"),
        "pipeline approval token": ("POST /api/pipelines/approve/{token}", "token"),
        "created api key": ("POST /api/auth/keys", "key"),
        "bootstrap api key": ("POST /api/auth/keys/bootstrap", "key"),
    }
    registry = SecretRegistry()
    values: dict[str, str] = {}
    for label, (route, name) in answers.items():
        values[label] = secrets.token_urlsafe(32)
        answer = {"status": 202, "headers": {}, "body": {name: values[label], "status": "ok"}}
        recorder_v3_redact.capture_response_secrets(
            registry, answer, route=route, fields=_policy_fields()
        )
    missing = sorted(label for label, value in values.items() if value not in _values(registry))
    assert not missing, f"server-minted values not captured by the declared fields: {missing}"


def test_grant_file_secret_leaves_are_the_declared_six(tmp_path: Path) -> None:
    leaves = list(pilot_policy.load_policy()["GRANT_FILE_SECRET_LEAVES"])
    declared = sorted(GRANT_FILE_LEAVES - set(leaves))
    extra = sorted(set(leaves) - GRANT_FILE_LEAVES)
    assert not declared and not extra and len(leaves) == len(set(leaves)), (
        f"GRANT_FILE_SECRET_LEAVES lacks {declared} and adds {extra}"
    )
    password = secrets.token_urlsafe(32)
    values = {
        "managed_api_token": secrets.token_urlsafe(32),
        "signature": secrets.token_hex(32),
        "payload_checksum": secrets.token_hex(32),
        "dsn password": password,
        "falkordb password": secrets.token_urlsafe(32),
        "qdrant api_key": secrets.token_urlsafe(32),
    }
    deployment = secrets.token_hex(8)
    grant = {
        "managed_api_token": values["managed_api_token"],
        "signature": values["signature"],
        "payload_checksum": values["payload_checksum"],
        "deployment": {"token": deployment},
        "capabilities": {
            "postgres": {"mode": "direct", "dsn": _dsn(password)},
            "falkordb": {"mode": "direct", "password": values["falkordb password"]},
            "qdrant": {"mode": "direct", "api_key": values["qdrant api_key"]},
        },
    }
    path = tmp_path / "grant.json"
    path.write_text(json.dumps(grant))
    registry = SecretRegistry()
    recorder_v3_redact.capture_grant_file(registry, path, leaves=leaves)
    missing = sorted(label for label, value in values.items() if value not in _values(registry))
    public = bool({"direct", deployment} & _values(registry))
    assert not missing, f"declared grant file leaves not registered: {missing}"
    assert not public, "a non-secret or confined grant file leaf is registered"


def test_grant_file_leaf_kinds_are_placeholder_names(tmp_path: Path) -> None:
    grant = {
        "managed_api_token": secrets.token_urlsafe(32),
        "signature": secrets.token_hex(32),
        "payload_checksum": secrets.token_hex(32),
        "capabilities": {
            "postgres": {"dsn": _dsn(secrets.token_urlsafe(32))},
            "falkordb": {"password": secrets.token_urlsafe(32)},
            "qdrant": {"api_key": secrets.token_urlsafe(32)},
        },
    }
    path = tmp_path / "grant.json"
    path.write_text(json.dumps(grant))
    registry = SecretRegistry()
    recorder_v3_redact.capture_grant_file(registry, path, leaves=sorted(GRANT_FILE_LEAVES))
    kinds = sorted(entry.kind for entry in registry.entries())
    malformed = sorted(kind for kind in kinds if PLACEHOLDER_KIND.fullmatch(kind) is None)
    assert len(kinds) == len(GRANT_FILE_LEAVES), f"{len(kinds)} grant file leaves registered"
    assert not malformed, f"grant file kinds that are not placeholder names: {malformed}"
    assert len(set(kinds)) == len(kinds), f"two grant file leaves share a kind: {kinds}"


def test_writer_refuses_registry_value_and_leaves_no_file(tmp_path: Path) -> None:
    registry = SecretRegistry()
    value = secrets.token_urlsafe(32)
    registry.register(value, "probe")
    path = tmp_path / "case.json"
    with pytest.raises(WriteRefusedError, match="registered probe value"):
        pilot_writer.write_committed(
            path, {"body": {"note": value}}, registry=registry, scratch_root=tmp_path
        )
    assert list(tmp_path.iterdir()) == [], "a refused write left a file behind"
    pilot_writer.write_committed(
        path, {"body": {"note": placeholder("probe")}}, registry=registry, scratch_root=tmp_path
    )
    assert path.read_text() == pilot_writer.serialize({"body": {"note": placeholder("probe")}})


PER_USER_TEMP_PATHS = {
    "private spelling under a run home": (
        "/private/var/folders/ab/cdefgh/T/x/home/Library/LaunchAgents/synthetic.plist"
    ),
    "short spelling under a run home": (
        "/var/folders/ab/cdefgh/T/x/home/Library/LaunchAgents/synthetic.plist"
    ),
    "private spelling": "/private/var/folders/ab/cdefgh/T/x/Library/LaunchAgents/synthetic.plist",
    "short spelling": "/var/folders/ab/cdefgh/T/x/Library/LaunchAgents/synthetic.plist",
}


def _recorded_fields(path: str) -> dict[str, dict[str, Any]]:
    """One synthetic case per recorded field, each holding ``path`` in that field only."""
    argv = ["launchctl", "bootstrap", "gui/501", path]
    return {
        "stub argv": {
            "side_effects": [
                {"channel": "external_argv", "match": {"tools": ["launchctl"]}, "calls": [argv]}
            ]
        },
        "response body": {"response": {"body": {"text": " ".join(argv)}}},
        "db delta": {"db_delta": {"rows": [{"table": "synthetic", "value": path}]}},
    }


def test_writer_refuses_a_per_user_temp_path_in_every_recorded_field(tmp_path: Path) -> None:
    target = tmp_path / "case.json"
    admitted: list[str] = []
    for spelling, path in PER_USER_TEMP_PATHS.items():
        for field, case in _recorded_fields(path).items():
            try:
                pilot_writer.write_committed(
                    target, case, registry=SecretRegistry(), scratch_root=tmp_path
                )
            except WriteRefusedError as refused:
                assert path not in str(refused), "a refusal printed the refused path"
            else:
                admitted.append(f"{spelling} in {field}")
                target.unlink()
    assert admitted == [], f"the writer admits a per-user temp path: {admitted}"
    assert list(tmp_path.iterdir()) == [], "a refused write left a file behind"


def test_no_committed_case_or_template_holds_a_per_user_temp_path() -> None:
    corpus = CONTRACTS / "v3"
    holding = sorted(
        str(path.relative_to(CONTRACTS))
        for path in corpus.rglob("*")
        if path.is_file()
        and path.suffix in pilot_scan.DATA_SUFFIXES
        and "/var/folders/" in path.read_text()
    )
    assert any(corpus.glob("*.json")), "the v3 corpus holds no case"
    assert any((corpus / "templates").rglob("*.json")), "the v3 corpus holds no template"
    assert holding == [], f"committed corpus files hold a per-user temp path: {holding}"


def test_writer_refuses_a_path_outside_its_targets(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    target, outside = tmp_path / "target", tmp_path / "outside"
    monkeypatch.setattr(pilot_writer, "TARGET_DIRS", (target,))
    path = outside / "case.json"
    try:
        pilot_writer.write_committed(path, {"body": {"note": "plain"}}, registry=SecretRegistry())
    except WriteRefusedError:
        refused = True
    else:
        refused = False
    assert refused, "a path outside the writer's targets was written"
    assert not path.exists(), "a refused write left a file behind"
    inside = target / "case.json"
    pilot_writer.write_committed(inside, {"body": {"note": "plain"}}, registry=SecretRegistry())
    assert inside.exists(), "a path inside the writer's targets was not written"


def test_writer_targets_include_the_pin_directory() -> None:
    pin_module = CONTRACTS / "v3_pins" / "pilot_probe.py"
    covered = any(pin_module.is_relative_to(target) for target in pilot_writer.TARGET_DIRS)
    assert covered, "the pin directory is outside the writer's targets"
    assert pilot_writer.refusals(pin_module, "PILOT = ()\n", registry=SecretRegistry()) == [], (
        "a plain pin module is refused in the pin directory"
    )


def test_writer_scratch_root_admits_only_its_own_tree_outside_the_checkout(
    tmp_path: Path,
) -> None:
    scratch, other = tmp_path / "scratch", tmp_path / "other"
    plain = {"body": {"note": "plain"}}
    inside = scratch / "case.json"
    pilot_writer.write_committed(inside, plain, registry=SecretRegistry(), scratch_root=scratch)
    assert inside.exists(), "a path under the scratch root was not written"
    for path, root in (
        (other / "case.json", scratch),
        (scratch / ".." / "other" / "escape.json", scratch),
        (CONTRACTS / "scratch_probe" / "case.json", CONTRACTS / "scratch_probe"),
    ):
        with pytest.raises(WriteRefusedError, match="outside|inside the checkout"):
            pilot_writer.write_committed(path, plain, registry=SecretRegistry(), scratch_root=root)
        assert not path.exists(), "a refused write left a file behind"
    assert not (CONTRACTS / "scratch_probe").exists(), "a refused write made a directory"


def test_an_ancestor_scratch_root_never_admits_a_checkout_path() -> None:
    checkout = pilot_scan.REPO_ROOT.resolve()
    ancestor = checkout.parent
    for path in (
        CONTRACTS / "scratch_probe" / "ancestor.json",
        checkout / "src" / "scratch_probe.json",
    ):
        refusal = pilot_writer.target_refusal(path, scratch_root=ancestor)
        assert refusal is not None, "an ancestor scratch root admitted a path inside the checkout"
    beside = ancestor / f"{checkout.name}-scratch-probe" / "case.json"
    assert pilot_writer.target_refusal(beside, scratch_root=ancestor) is None, (
        "an ancestor scratch root refused a path outside the checkout"
    )


def test_scan_covers_exactly_writer_target_dirs() -> None:
    targets = set(pilot_writer.TARGET_DIRS)
    assert CONTRACTS / "v3" in targets, "the writer's targets miss the v3 corpus"
    assert targets == EXPECTED_TARGETS, "the writer's targets differ from the corpus dirs"
    assert set(pilot_scan.scanned_dirs()) == targets, "the scan covers other directories"


WRITE_METHODS = {"write_text", "write_bytes", "mkdir", "touch", "symlink_to"}
MOVE_METHODS = {"rename", "replace"}
MODULE_DESTINATIONS = {"copy", "copy2", "copyfile", "copytree", "move", "rename", "replace"}
WILD = "\0"  # a path segment the lint cannot resolve
PACKAGE = "tests.contracts"


@dataclass(frozen=True)
class _ModuleRef:
    name: str


@dataclass(frozen=True)
class _Namespace:
    """A parsed argparse result: each option's destination and its default's values."""

    defaults: tuple[tuple[str, frozenset[Path | str]], ...]


Value = Path | str | _ModuleRef | _Namespace
Env = dict[str, set[Value]]


def _touches_target(path: Path) -> bool:
    """Whether ``path`` lies under a target, or reaches into one through an unresolved segment."""
    parts = path.parts
    cut = parts.index(WILD) if WILD in parts else len(parts)
    prefix = Path(*parts[:cut])
    return any(
        prefix.is_relative_to(target) or (cut < len(parts) and target.is_relative_to(prefix))
        for target in EXPECTED_TARGETS
    )


class _Resolver:
    """Resolves path expressions of one module from ``__file__``, its constants and imports."""

    def __init__(self, file: Path, modules: Mapping[str, Env]) -> None:
        self.file = file
        self.modules = modules

    def paths(self, node: ast.expr, env: Env) -> set[Path]:
        return {value for value in self.values(node, env) if isinstance(value, Path)}

    def values(self, node: ast.expr, env: Env) -> set[Value]:
        if isinstance(node, ast.Name):
            return {self.file} if node.id == "__file__" else set(env.get(node.id, set()))
        if isinstance(node, ast.Constant) and isinstance(node.value, str):
            return {node.value}
        if isinstance(node, ast.Attribute):
            return self._attribute(node, env)
        if isinstance(node, ast.Subscript) and isinstance(node.value, ast.Attribute):
            index = node.slice.value if isinstance(node.slice, ast.Constant) else None
            if node.value.attr == "parents" and isinstance(index, int):
                bases = self.paths(node.value.value, env)
                return {base.parents[index] for base in bases if index < len(base.parents)}
        if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Div):
            right = node.right
            leaf = right.value if isinstance(right, ast.Constant) else None
            segment = leaf if isinstance(leaf, str) else WILD
            return {left / segment for left in self.paths(node.left, env)}
        if isinstance(node, ast.Call):
            return self._call(node, env)
        return set()

    def _attribute(self, node: ast.Attribute, env: Env) -> set[Value]:
        if node.attr == "parent":
            return {path.parent for path in self.paths(node.value, env)}
        found: set[Value] = set()
        for base in self.values(node.value, env):
            if isinstance(base, _ModuleRef):
                found |= self.modules.get(base.name, {}).get(node.attr, set())
            elif isinstance(base, _Namespace):
                for dest, values in base.defaults:
                    found |= values if dest == node.attr else set()
        return found

    def _call(self, node: ast.Call, env: Env) -> set[Value]:
        func = node.func
        name = func.id if isinstance(func, ast.Name) else getattr(func, "attr", "")
        if name in {"Path", "PurePath"} and node.args:
            found: set[Value] = set()
            for value in self.values(node.args[0], env):
                if isinstance(value, Path) or (isinstance(value, str) and value.startswith("/")):
                    found.add(Path(value))
            return found
        if not isinstance(func, ast.Attribute):
            return set()
        if name in {"resolve", "absolute", "expanduser"}:
            return set(self.paths(func.value, env))
        if name == "joinpath":
            return {path / WILD for path in self.paths(func.value, env)}
        if name in {"with_name", "with_suffix", "with_stem"}:
            return {path.parent / WILD for path in self.paths(func.value, env)}
        return set()


def _bind_imports(tree: ast.Module, env: Env, modules: Mapping[str, Env]) -> None:
    for node in tree.body:
        if isinstance(node, ast.ImportFrom) and node.module:
            for alias in node.names:
                local = alias.asname or alias.name
                if node.module == PACKAGE:
                    env[local] = {_ModuleRef(alias.name)}
                elif node.module.startswith(f"{PACKAGE}."):
                    source = modules.get(node.module.removeprefix(f"{PACKAGE}."), {})
                    env[local] = set(source.get(alias.name, set()))
        elif isinstance(node, ast.Import):
            for alias in node.names:
                if alias.asname and alias.name.startswith(f"{PACKAGE}."):
                    env[alias.asname] = {_ModuleRef(alias.name.removeprefix(f"{PACKAGE}."))}


def _argparse_defaults(nodes: list[ast.stmt], env: Env, resolver: _Resolver) -> _Namespace:
    defaults: list[tuple[str, frozenset[Path | str]]] = []
    for root in nodes:
        for call in ast.walk(root):
            if not isinstance(call, ast.Call) or getattr(call.func, "attr", "") != "add_argument":
                continue
            options = [str(arg.value) for arg in call.args if isinstance(arg, ast.Constant)]
            first = options[0] if options else ""
            dest = next((option for option in options if option.startswith("--")), first)
            for keyword in call.keywords:
                if keyword.arg == "dest" and isinstance(keyword.value, ast.Constant):
                    dest = str(keyword.value.value)
                if keyword.arg == "default":
                    values = resolver.values(keyword.value, env)
                    kept = frozenset(v for v in values if isinstance(v, Path | str))
                    defaults.append((dest.lstrip("-").replace("-", "_"), kept))
    return _Namespace(tuple(defaults))


def _bind_scope(nodes: list[ast.stmt], env: Env, resolver: _Resolver) -> None:
    """Bind every assignment of the scope in line order; a rebound name keeps every value."""
    namespace = _argparse_defaults(nodes, env, resolver)
    assigns = [
        node
        for root in nodes
        for node in ast.walk(root)
        if isinstance(node, ast.Assign | ast.AnnAssign)
    ]
    for node in sorted(assigns, key=lambda item: (item.lineno, item.col_offset)):
        value = node.value
        if value is None:
            continue
        parsed = isinstance(value, ast.Call) and getattr(value.func, "attr", "") == "parse_args"
        values: set[Value] = {namespace} if parsed else resolver.values(value, env)
        for target in node.targets if isinstance(node, ast.Assign) else [node.target]:
            if isinstance(target, ast.Name):
                env.setdefault(target.id, set()).update(values)


def _module_env(tree: ast.Module, resolver: _Resolver, modules: Mapping[str, Env]) -> Env:
    env: Env = {}
    _bind_imports(tree, env, modules)
    top = [node for node in tree.body if isinstance(node, ast.Assign | ast.AnnAssign)]
    _bind_scope(list(top), env, resolver)
    return env


def _written(node: ast.Call) -> list[ast.expr]:
    """The expressions naming the paths a call writes, creates or moves into."""
    func = node.func
    if isinstance(func, ast.Name):
        mode = next((k.value for k in node.keywords if k.arg == "mode"), None)
        mode = node.args[1] if len(node.args) > 1 else mode
        writes = isinstance(mode, ast.Constant) and bool(set("wax+") & set(str(mode.value)))
        return node.args[:1] if func.id == "open" and writes else []
    if not isinstance(func, ast.Attribute):
        return []
    if isinstance(func.value, ast.Name) and func.value.id in {"os", "shutil"}:
        if func.attr == "open":
            return node.args[:1]
        return node.args[1:2] if func.attr in MODULE_DESTINATIONS else []
    if func.attr in MOVE_METHODS:
        return [func.value, *node.args[:1]]
    if func.attr in WRITE_METHODS:
        return [func.value]
    if func.attr == "open":
        mode = node.args[0] if node.args else None
        if isinstance(mode, ast.Constant) and set("wax+") & set(str(mode.value)):
            return [func.value]
    return []


def _function_env(fn: ast.FunctionDef | ast.AsyncFunctionDef, base: Env, r: _Resolver) -> Env:
    env: Env = {name: set(values) for name, values in base.items()}
    positional = [*fn.args.posonlyargs, *fn.args.args]
    defaulted = positional[len(positional) - len(fn.args.defaults) :]
    pairs = [*zip(defaulted, fn.args.defaults, strict=True)]
    keywords = zip(fn.args.kwonlyargs, fn.args.kw_defaults, strict=True)
    pairs += [(arg, default) for arg, default in keywords if default is not None]
    for arg, default in pairs:
        env[arg.arg] = r.values(default, base)
    _bind_scope(fn.body, env, r)
    return env


def _writes_into_targets(
    source: str, *, file: Path, modules: Mapping[str, Env] | None = None
) -> list[str]:
    """Lines of ``source`` that write a path resolving under a target directory."""
    tree = ast.parse(source)
    resolver = _Resolver(file, modules or {})
    base = _module_env(tree, resolver, modules or {})
    functions = [n for n in ast.walk(tree) if isinstance(n, ast.FunctionDef | ast.AsyncFunctionDef)]
    scopes: list[tuple[ast.AST, Env]] = [
        (fn, _function_env(fn, base, resolver)) for fn in functions
    ]
    scopes.append((tree, base))
    hits: set[int] = set()
    checked: set[int] = set()
    for root, env in scopes:
        for node in ast.walk(root):
            if not isinstance(node, ast.Call) or id(node) in checked:
                continue
            checked.add(id(node))
            for expression in _written(node):
                if any(_touches_target(path) for path in resolver.paths(expression, env)):
                    hits.add(node.lineno)
    return [f"line {line}" for line in sorted(hits)]


def _contract_modules() -> dict[str, Env]:
    """Every contracts module's top-level bindings, iterated so imported constants resolve."""
    files = sorted(CONTRACTS.rglob("*.py"))
    trees = {".".join(path.relative_to(CONTRACTS).with_suffix("").parts): path for path in files}
    modules: dict[str, Env] = {}
    for _ in range(3):
        for name, path in trees.items():
            resolver = _Resolver(path, modules)
            modules[name] = _module_env(ast.parse(path.read_text()), resolver, modules)
    return modules


LINT_FLAGGED = (
    "from pathlib import Path\nCONTRACTS = Path(__file__).resolve().parent\n"
    'path = CONTRACTS / "v3" / "case.json"\npath.write_text("{}")\n',
    "import argparse\nfrom pathlib import Path\nfrom tests.contracts.corpus_v3 import V3_DIR\n"
    "def main(argv):\n    parser = argparse.ArgumentParser()\n"
    '    parser.add_argument("--out", type=Path, default=V3_DIR)\n'
    '    args = parser.parse_args(argv)\n    (args.out / "c.json").write_bytes(b"")\n',
)
LINT_CLEAN = (
    "import tempfile\nfrom pathlib import Path\n"
    'scratch = Path(tempfile.mkdtemp())\n(scratch / "edge").mkdir()\n',
    'def materialize(root):\n    target = root / "v3" / "x.json"\n    target.write_text("")\n',
)


def test_no_other_module_writes_into_target_dirs() -> None:
    modules = _contract_modules()
    synthetic = CONTRACTS / "synthetic_writer.py"
    for source in LINT_FLAGGED:
        assert _writes_into_targets(source, file=synthetic, modules=modules), "a write is missed"
    for source in LINT_CLEAN:
        assert not _writes_into_targets(source, file=synthetic, modules=modules), "a false hit"
    offenders: dict[str, list[str]] = {}
    for path in sorted(CONTRACTS.rglob("*.py")):
        if path.name == "pilot_writer.py" or path.name.startswith("test_"):
            continue
        hits = _writes_into_targets(path.read_text(), file=path, modules=modules)
        if hits:
            offenders[str(path.relative_to(CONTRACTS))] = hits
    assert offenders == {}, f"a module other than the writer writes into a target: {offenders}"


@contextmanager
def _schema_columns(tmp_path: Path) -> Iterator[dict[tuple[str, str], dict[str, str]]]:
    """The migrated schema's columns and types, ``{(schema, table): {column: data_type}}``."""
    home = tmp_path / "schema-home"
    home.mkdir(parents=True, exist_ok=True)
    with recorder_v3.open_run_database() as run:
        _apply_schema(run.url, home)
        with run.connect() as connection:
            rows = connection.execute(
                "SELECT table_schema, table_name, column_name, data_type"
                " FROM information_schema.columns"
                " WHERE table_schema IN ('public', 'gobby_agent_auth')"
            ).fetchall()
        columns: dict[tuple[str, str], dict[str, str]] = {}
        for schema, table, column, data_type in rows:
            columns.setdefault((schema, table), {})[column] = data_type
        yield columns


WHOLE_TABLES = {
    ("public", "secrets"),
    ("public", "secret_key_material"),
    ("public", "api_keys"),
    ("public", "auth_sessions"),
}


def test_disposition_names_exist_in_migrated_schema(tmp_path: Path) -> None:
    table = secret_dispositions.load_dispositions()
    assert table.entries, "the disposition table is empty"
    assert set(table.whole_tables) >= WHOLE_TABLES, "the four whole tables are not held"
    with _schema_columns(tmp_path) as columns:
        missing = sorted(
            f"{entry.schema}.{entry.table}.{entry.column}"
            for entry in table.entries
            if entry.column not in columns.get((entry.schema, entry.table), {})
        )
        assert missing == [], "an entry names a column the migrated schema lacks"
        assert all(pair in columns for pair in table.whole_tables), "a whole table is absent"


def test_every_column_of_exported_tables_has_disposition(tmp_path: Path) -> None:
    table = secret_dispositions.load_dispositions()
    selected = [entry for entry in table.entries if entry.realdata in SELECTING_RULES]
    assert selected, "no table has a selected column"
    exported = {(entry.schema, entry.table) for entry in selected}
    with _schema_columns(tmp_path) as columns:
        for schema_table in sorted(exported):
            named = {
                entry.column
                for entry in table.entries
                if (entry.schema, entry.table) == schema_table
            }
            assert named == set(columns[schema_table]), f"{schema_table} entries differ"


def test_recorder_denylist_regenerates_from_table() -> None:
    generated = secret_dispositions.recorder_denylist()
    assert generated, "the generated recorder denylist is empty"
    assert generated == recorder_v3_redact.denylist(), "the recorder's denylist is not generated"


def _parse_482() -> tuple[set[tuple[str, str]], str, set[tuple[str, str]]]:
    text = MIGRATION.read_text()
    listed = re.search(r"relname NOT IN \(([^)]*)\)", text)
    regex = re.search(r"attname !~ '([^']*)'", text)
    pair_block = text.split("a.attname) NOT IN (", 1)[-1].split(");", 1)[0]
    pairs = re.findall(r"\('([a-z_]+)', '([a-z_]+)'\)", pair_block)
    assert listed and regex and len(pairs) == 10, "the migration no longer parses"
    tables = {("public", name) for name in re.findall(r"'([a-z_]+)'", listed.group(1))}
    return tables, regex.group(1), set(pairs)


def test_table_matches_migration_482() -> None:
    tables, regex, pairs = _parse_482()
    table = secret_dispositions.load_dispositions()
    assert set(table.whole_tables) == tables, "the whole tables differ from the migration"
    assert table.column_regex == regex, "the column regex differs from the migration"
    denied = {
        (entry.table, entry.column)
        for entry in table.entries
        if entry.schema == "public" and entry.recorder == "deny"
    }
    assert pairs <= denied, "a pair of the migration is not denied"
    explicit = {(table_name, column) for _schema, table_name, column in table.explicit_pairs}
    assert explicit == pairs, "the explicit pairs differ from the migration"


def test_compound_token_components_and_encodings_replaced() -> None:
    first, second = secrets.token_urlsafe(16), secrets.token_hex(12)
    token = f"gobby-agent-v1.{first}.{second}"
    registry = SecretRegistry()
    registry.register(token, "agent_token")
    marker = placeholder("agent_token")
    texts = {
        "component one": f"seen {first} here",
        "component two": f"seen {second} here",
        "quote_plus": f"seen {quote_plus(token)} here",
        "quote": f"seen {quote(token, safe='')} here",
        "base64": f"seen {base64.b64encode(token.encode()).decode()} here",
    }
    for what, text in texts.items():
        replaced = registry.redact(text) == f"seen {marker} here"
        assert replaced, f"the {what} form survives"
    assert registry.redact("gobby-agent-v1 prefix") == "gobby-agent-v1 prefix", "a short part"


def test_request_template_with_secret_refused(tmp_path: Path) -> None:
    registry = SecretRegistry()
    value = secrets.token_urlsafe(32)
    registry.register(value, "probe")
    templates = tmp_path / "templates"
    templates.mkdir()
    template = {
        "request": {"method": "GET", "path": "/api/auth/status", "headers": {"X-Note": value}}
    }
    with pytest.raises(WriteRefusedError, match="registered"):
        pilot_writer.write_committed(
            templates / "probe.json", template, registry=registry, scratch_root=tmp_path
        )
    header = {"request": {"headers": {"Authorization": placeholder("probe")}}}
    with pytest.raises(WriteRefusedError) as refused:
        pilot_writer.write_committed(
            templates / "header.json", header, registry=registry, scratch_root=tmp_path
        )
    assert "outside" not in str(refused.value), "the header template is refused by its place"
    assert list(templates.iterdir()) == [], "a refused template was written"


def _seal_values() -> list[tuple[str, str]]:
    vector = json.loads(SEAL_VECTOR.read_text())
    found: list[tuple[str, str]] = []

    def walk(node: Any, where: str) -> None:
        if isinstance(node, dict):
            for key, value in node.items():
                walk(value, f"{where}/{key}")
        elif isinstance(node, list):
            for index, value in enumerate(node):
                walk(value, f"{where}/{index}")
        elif isinstance(node, str) and node:
            found.append((where, node))

    walk(vector, "")
    return found


def test_seal_plaintext_only_in_source_fixture(tmp_path: Path) -> None:
    values = dict(_seal_values())
    plaintext = values["/secret_plaintext"]
    target = tmp_path / "v3"
    target.mkdir()
    copy = target / "comms_webhook_verify.json"
    shutil.copy(CONTRACTS / "v3" / "comms_webhook_verify.json", copy)
    case = json.loads(copy.read_text())
    copy.write_text(json.dumps({**case, "response": {**case["response"], "body": plaintext}}))
    hits = pilot_scan.scan_dirs([target])
    assert hits, "the scan passes a planted seal plaintext"
    assert any("secret_seal_vector" in hit for hit in hits), "the hit does not name the vector"
    for where, value in values.items():
        (target / "comms_webhook_verify.json").write_text(json.dumps({**case, "mask": [value]}))
        assert pilot_scan.scan_dirs([target]), f"the scan passes the seal value at {where}"
    listed = subprocess.run(
        ["git", "-C", str(REPO_ROOT), "grep", "-l", "-F", "-e", plaintext],
        capture_output=True,
        text=True,
        check=False,
    ).stdout.split()
    assert listed == [str(SEAL_VECTOR.relative_to(REPO_ROOT))], "the plaintext is elsewhere"


def test_denied_primary_key_regression() -> None:
    entry = {
        "table": "api_keys",
        "key": ["id"],
        "columns": "all",
        "order": "set",
        "normalizers": {"id": "uuid_ordinal"},
    }
    row = {"id": "0e9d8c7b-6a59-4f3e-8d2c-1b0a9f8e7d6c", "key_hash": secrets.token_hex(32)}
    delta = recorder_v3.table_delta([], [row], entry, window=WINDOW)
    denied = delta["added"] == [{"id": "@uuid:1@", "key_hash": "@denied@"}]
    assert denied, "a denied table's row shows a raw value or a raw key"


def _context(tmp_path: Path) -> RecipeContext:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    client = httpx.Client(transport=httpx.MockTransport(lambda _r: httpx.Response(200, json={})))
    return RecipeContext(run_home=home, client=client, operator=operator, registry=SecretRegistry())


def test_every_fixture_owned_secret_has_minimum_length(tmp_path: Path) -> None:
    owned = recorder_v3_credentials.fixture_owned_secrets(_context(tmp_path))
    forms = {f"invalid:{form}" for form in INVALID_FORMS}
    recipes = (set(BARE_CREDENTIALS) | set(CREDENTIAL_KINDS) | forms) - VALUELESS
    expected = recipes | {"test_user_password", "config_secret_value"}
    assert set(owned) >= expected, "a value-bearing recipe kind or form is not enumerated"
    short = sorted(name for name, value in owned.items() if len(value) < MIN_SECRET_CHARS)
    assert short == [], "a fixture-owned secret is shorter than the minimum"
    registry = SecretRegistry()
    with pytest.raises(SecretTooShortError):
        registry.register(secrets.token_hex(12)[:23], "probe")
    registry.register(secrets.token_hex(12), "probe")


def _regex_hits_accounted(regex: str, shows: set[tuple[str, str, str]]) -> list[str]:
    unaccounted: list[str] = []
    for path in sorted((CONTRACTS / "v3").glob("*.json")):
        case = json.loads(path.read_text())
        for entry in case.get("db_delta", []) if isinstance(case, dict) else []:
            schema, _, table = entry["table"].rpartition(".")
            images = [*entry.get("added", []), *entry.get("removed", [])]
            columns = {column for image in images for column in image}
            for column in sorted(columns):
                if not re.search(regex, column) or (schema or "public", table, column) in shows:
                    continue
                if any(image.get(column, "@denied@") != "@denied@" for image in images):
                    unaccounted.append(f"{path.name}: {entry['table']}.{column}")
    return unaccounted


def test_explicit_show_entries_pinned_and_regex_hits_accounted() -> None:
    table = secret_dispositions.load_dispositions()
    assert set(table.shows) == EXPLICIT_SHOWS, "the explicit show entries differ from the pin"
    assert all(table.shows.values()), "a show entry has no reason"
    assert _regex_hits_accounted(table.column_regex, EXPLICIT_SHOWS) == [], (
        "a recorded column matches the regex without a show entry or the denied form"
    )


KINDS_BEFORE_FIRST_CASE = {
    "bootstrap_key",
    "managed_signing_key",
    "grant_signing_secret",
    "database_url",
    "test_user_password",
    "test_user_password_hash",
}


def _probe_corpus(root: Path) -> Path:
    templates = root / "templates"
    templates.mkdir(parents=True)
    template = {
        "schema_version": 3,
        "name": "pilot_probe_status",
        "kind": "http",
        "family": "pilot_probe",
        "backend": "up",
        "credential": "operator",
        "ledger_key": "HTTP GET /api/auth/status",
        "request": {
            "method": "GET",
            "path": "/api/auth/status",
            "query": {},
            "headers": {},
            "body": None,
        },
        "mask": [],
    }
    (templates / "pilot_probe_status.json").write_text(json.dumps(template))
    manifest = {
        "schema_version": 3,
        "cases": ["pilot_probe_status.json"],
        "families": {"pilot_probe": {"parity": "proxy", "origin": "python"}},
        "shared_families": ["pilot_probe"],
    }
    (root / "manifest.json").write_text(json.dumps(manifest))
    return root


def test_registry_seeded_from_run_home_before_first_case(tmp_path: Path) -> None:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    key = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {key}\n")
    url = _run_url()
    registry = SecretRegistry()
    recorder_v3_redact.seed_from_run_home(registry, run_home=home, database_url=url)
    values = _values(registry)
    seeded, alone = {key, url} <= values, TEST_HUB_USER in values
    assert seeded, "the run home's key or the run URL is not registered"
    assert not alone, "the hub password is registered alone"
    started: list[set[str]] = []
    keys: list[bytes] = []

    def on_started(daemon: RecorderDaemon, seeded: SecretRegistry) -> None:
        started.append({entry.kind for entry in seeded.entries()})
        keys.append((daemon.home / "capability_signing_key").read_bytes())

    def on_case(case: RecordedCase, daemon: RecorderDaemon) -> None:
        keys.append((daemon.home / "capability_signing_key").read_bytes())

    with pilot_replay.provider_edge(tmp_path / "edge") as edge:
        pilot_replay.record_family(
            "pilot_probe",
            corpus_dir=_probe_corpus(tmp_path / "corpus"),
            scratch=tmp_path / "scratch",
            hooks=RecordHooks(on_started=on_started, on_case=on_case),
            edge=edge,
        )
    assert started and KINDS_BEFORE_FIRST_CASE <= started[0], "a secret is missing at start"
    unchanged = len(keys) >= 2 and len(set(keys)) == 1
    assert unchanged, "the capability signing key changed"


def test_realdata_rules_admit_no_text_as_typed_and_name_their_provenance(tmp_path: Path) -> None:
    table = secret_dispositions.load_dispositions()
    selected = [entry for entry in table.entries if entry.realdata in SELECTING_RULES]
    assert selected, "the table selects no column"
    assert {entry.realdata for entry in table.entries} == set(RULES), "the rule set differs"
    by_name = {(entry.schema, entry.table, entry.column): entry for entry in table.entries}
    assert all(by_name[name].realdata == "presence" for name in PRESENCE_COLUMNS)
    for entry in selected:
        assert entry.provenance and entry.reason, f"{entry.table}.{entry.column} lacks provenance"
        if entry.realdata == "vocab":
            assert entry.vocabulary, f"{entry.table}.{entry.column} has an empty vocabulary"
    with _schema_columns(tmp_path) as columns:
        for entry in selected:
            if entry.realdata == "typed":
                data_type = columns[(entry.schema, entry.table)][entry.column]
                assert data_type in NON_TEXT_TYPES, f"{entry.table}.{entry.column} is text"


def _table_file(tmp_path: Path, name: str, entry: dict[str, Any]) -> Path:
    path = tmp_path / f"{name}.json"
    document = {
        "schema_version": 1,
        "column_regex": "secret",
        "whole_tables": [],
        "entries": [entry],
    }
    path.write_text(json.dumps(document))
    return path


PRESENCE_ENTRY = {
    "schema": "public",
    "table": "tasks",
    "column": "closed_commit_sha",
    "recorder": "show",
    "realdata": "presence",
    "provenance": "text column",
    "reason": "synthetic control",
}


def test_disposition_loader_refuses_ident_rule_and_pattern_key(tmp_path: Path) -> None:
    refused: dict[str, dict[str, Any]] = {
        "ident": {**PRESENCE_ENTRY, "realdata": "ident"},
        "other": {**PRESENCE_ENTRY, "realdata": "free_text"},
        **{
            f"pattern-{rule}": {**PRESENCE_ENTRY, "realdata": rule, "pattern": "^[0-9a-f]{40}$"}
            for rule in RULES
        },
    }
    for name, entry in refused.items():
        with pytest.raises(DispositionError, match="closed_commit_sha"):
            secret_dispositions.load_dispositions(_table_file(tmp_path, name, entry))
    loaded = secret_dispositions.load_dispositions(_table_file(tmp_path, "control", PRESENCE_ENTRY))
    assert len(loaded.entries) == 1, "the well-formed presence entry does not load"


def test_committed_table_distinguishes_only_the_project_name_by_its_id() -> None:
    table = secret_dispositions.load_dispositions()
    distinct = {
        (entry.schema, entry.table, entry.column): entry.distinct_by
        for entry in table.entries
        if entry.distinct_by
    }
    assert distinct == {("public", "projects", "name"): "id"}, (
        f"the distinct_by entries are {distinct}, not public.projects.name by id"
    )
    by_name = {(entry.schema, entry.table, entry.column): entry for entry in table.entries}
    assert by_name[("public", "projects", "id")].realdata == "typed", "projects.id is not typed"


def _synthetic_entry(table: str, column: str, realdata: str, **extra: Any) -> dict[str, Any]:
    entry: dict[str, Any] = {
        "schema": "public",
        "table": table,
        "column": column,
        "recorder": "show",
        "realdata": realdata,
        "provenance": "jsonb" if column == "tags" else "synthetic",
        "reason": "synthetic control",
    }
    if realdata == "vocab":
        entry["vocabulary"] = ["alpha"]
    entry.update(extra)
    return entry


def _distinct_table(tmp_path: Path, name: str, entries: list[dict[str, Any]]) -> Path:
    path = tmp_path / f"{name}.json"
    document = {
        "schema_version": 1,
        "column_regex": "secret",
        "whole_tables": [],
        "entries": entries,
    }
    path.write_text(json.dumps(document))
    return path


def _distinct_entries(**overrides: Any) -> list[dict[str, Any]]:
    """A synthetic table whose ``label`` is distinguished by its row's ``id``."""
    entries = {
        "id": _synthetic_entry("widgets", "id", "typed"),
        "label": _synthetic_entry("widgets", "label", "presence", distinct_by="id"),
        "note": _synthetic_entry("widgets", "note", "presence"),
        "tags": _synthetic_entry("widgets", "tags", "presence"),
        "kind": _synthetic_entry("widgets", "kind", "vocab"),
        "hidden": _synthetic_entry("widgets", "hidden", "withhold"),
        "owner_id": _synthetic_entry("owners", "owner_id", "typed"),
    }
    for column, extra in overrides.items():
        entries[column] = {**entries[column], **extra}
    return list(entries.values())


def test_disposition_loader_refuses_distinct_by_outside_presence_text(tmp_path: Path) -> None:
    error: DispositionError | None = None
    try:
        loaded = secret_dispositions.load_dispositions(
            _distinct_table(tmp_path, "control", _distinct_entries())
        )
    except DispositionError as exc:
        error = exc
    assert error is None, f"the well-formed distinct_by entry is refused: {error}"
    by_column = {entry.column: entry for entry in loaded.entries}
    assert by_column["label"].distinct_by == "id", "the loader dropped the distinct_by column"
    assert [entry.column for entry in loaded.entries if entry.distinct_by] == ["label"], (
        "an entry without distinct_by carries one"
    )
    refused: dict[str, tuple[str, dict[str, Any]]] = {
        "on-typed": ("id", {"id": {"distinct_by": "id"}}),
        "on-json-presence": ("tags", {"tags": {"distinct_by": "id"}}),
        "on-vocab": ("kind", {"kind": {"distinct_by": "id"}}),
        "on-withhold": ("hidden", {"hidden": {"distinct_by": "id"}}),
        "names-presence": ("label", {"label": {"distinct_by": "note"}}),
        "names-vocab": ("label", {"label": {"distinct_by": "kind"}}),
        "names-withheld": ("label", {"label": {"distinct_by": "hidden"}}),
        "names-itself": ("label", {"label": {"distinct_by": "label"}}),
        "names-absent": ("label", {"label": {"distinct_by": "missing"}}),
        "names-other-table": ("label", {"label": {"distinct_by": "owner_id"}}),
        "not-text": ("label", {"label": {"distinct_by": 1}}),
        "empty": ("label", {"label": {"distinct_by": ""}}),
    }
    for name, (column, overrides) in refused.items():
        with pytest.raises(DispositionError, match=re.escape(f"widgets.{column}")):
            secret_dispositions.load_dispositions(
                _distinct_table(tmp_path, name, _distinct_entries(**overrides))
            )
