"""Send-time signed headers: a family file declares them, and the sender and the Rust self-replay
produce them from the shared vectors.

Every family file and every header name here is synthetic. Requests are built ``httpx.Request``
objects or are sent into a counting transport, so nothing opens a socket; the keys are generated
in the test or derived from a vector label.
"""

from __future__ import annotations

import base64
import copy
import hashlib
import json
import logging
import secrets
from collections.abc import Mapping
from pathlib import Path
from typing import Any

import httpx
import pytest
from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey

from tests.contracts import pilot_policy, pilot_send, pilot_signing, recorder_daemon_v3, recorder_v3
from tests.contracts.pilot_policy import FamilyPolicyError, SendRefusedError
from tests.contracts.pilot_send import PolicyTransport
from tests.contracts.recorder_v3_redact import SecretRegistry

pytestmark = pytest.mark.unit

ORIGIN = "http://127.0.0.1:47303"
FAMILY = "synthetic_alpha"
OTHER = "synthetic_beta"
SIGNED_ROUTE = {"method": "POST", "route": "/api/synthetic-alpha/echo"}
UNSIGNED_ROUTE = {"method": "POST", "route": "/api/synthetic-alpha/plain"}
BODY = b'{"type":"synthetic_event","text":"a signed send"}'
TIMESTAMP = 1700000000
# An expected header value that stands for the vector's daemon_value.
DAEMON_VALUE = "@daemon_value@"
VECTOR_DOCUMENT = json.loads(Path(pilot_signing.VECTORS_PATH).read_text())
VECTORS = VECTOR_DOCUMENT["vectors"]
DECLARATIONS: dict[str, dict[str, Any]] = {
    "alpha_hmac": {
        "route": "POST /api/synthetic-alpha/echo",
        "secret": "synthetic_alpha_hmac_secret",
        "kind": "hmac_sha256",
        "header": "X-Synthetic-Signature",
        "timestamp_header": "X-Synthetic-Request-Timestamp",
        "signs": "v0:{timestamp}:{body}",
        "value": "v0={signature}",
        "encoding": "hex",
    },
    "alpha_ed25519": {
        "route": "POST /api/synthetic-alpha/echo",
        "secret": "synthetic_alpha_ed25519_public_key",
        "kind": "ed25519",
        "header": "X-Synthetic-Signature-Ed25519",
        "timestamp_header": "X-Synthetic-Signature-Timestamp",
        "signs": "{timestamp}{body}",
        "value": "{signature}",
        "encoding": "hex",
    },
    "alpha_token": {
        "route": "POST /api/synthetic-alpha/echo",
        "secret": "synthetic_alpha_token",
        "kind": "static_token",
        "header": "X-Synthetic-Secret-Token",
    },
}
SIGNED_NAMES = {
    "X-Synthetic-Signature",
    "X-Synthetic-Request-Timestamp",
    "X-Synthetic-Signature-Ed25519",
    "X-Synthetic-Signature-Timestamp",
    "X-Synthetic-Secret-Token",
}


class _Counting(httpx.BaseTransport):
    """Answers every request it receives and counts it; it stands in for the socket."""

    def __init__(self) -> None:
        self.requests: list[httpx.Request] = []

    def handle_request(self, request: httpx.Request) -> httpx.Response:
        self.requests.append(request)
        return httpx.Response(200, json={})


def _document(family: str, **extra: Any) -> dict[str, Any]:
    return {"family": family, "cannot_record": [], "admits": [], **extra}


def _write_family(directory: Path, family: str, **extra: Any) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    (directory / f"{family}.json").write_text(json.dumps(_document(family, **extra)))


def _families() -> dict[str, dict[str, Any]]:
    """The two synthetic families as the loader would return them: alpha declares the signers."""
    return {
        FAMILY: _document(
            FAMILY,
            routes={"echo": [SIGNED_ROUTE, UNSIGNED_ROUTE]},
            signed_headers=copy.deepcopy(DECLARATIONS),
        ),
        OTHER: _document(OTHER, routes={"echo": [{"method": "POST", "route": "/api/beta/echo"}]}),
    }


def _load_error(directory: Path) -> str | None:
    try:
        pilot_policy.load_family_policies(directory)
    except FamilyPolicyError as error:
        return str(error)
    return None


def _case(name: str, route: Mapping[str, str], family: str) -> dict[str, Any]:
    return {
        "name": name,
        "kind": "http",
        "family": family,
        "credential": "operator",
        "request": {"method": route["method"], "path": route["route"], "query": {}, "headers": {}},
    }


def _send(
    tmp_path: Path, case: Mapping[str, Any], headers: Mapping[str, str]
) -> tuple[int, str | None]:
    """Send ``case`` with the operator bearer plus ``headers``; return what reached the transport
    and the refusal."""
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    counting = _Counting()
    transport = PolicyTransport(
        counting, case=case, run_root=home.parent, origin=ORIGIN, families=_families()
    )
    request = case["request"]
    sent = {"Authorization": f"Bearer {operator}", "Content-Type": "application/json", **headers}
    with httpx.Client(transport=transport, trust_env=False) as client:
        try:
            client.request(
                request["method"], f"{ORIGIN}{request['path']}", headers=sent, content=BODY
            )
        except SendRefusedError as error:
            return len(counting.requests), str(error)
    return len(counting.requests), None


def _vector_daemon_value(vector: Mapping[str, Any]) -> str:
    """The daemon's half of a vector's key.

    A symmetric key is given to the daemon as itself, so its vector writes no key and the half is
    derived here from the label; an ed25519 vector writes its public key.
    """
    if vector["declaration"]["kind"] == "ed25519":
        return str(vector["daemon_value"])
    material = (VECTOR_DOCUMENT["key_prefix"] + vector["label"]).encode()
    return hashlib.sha256(material).hexdigest()


def _verifies(public_hex: str, signature_hex: str, message: bytes) -> bool:
    try:
        Ed25519PublicKey.from_public_bytes(bytes.fromhex(public_hex)).verify(
            bytes.fromhex(signature_hex), message
        )
    except (InvalidSignature, ValueError):
        return False
    return True


@pytest.mark.parametrize("vector", VECTORS, ids=[vector["name"] for vector in VECTORS])
def test_each_shared_vector_produces_its_headers(vector: Mapping[str, Any]) -> None:
    declaration = vector["declaration"]
    key = pilot_signing.vector_key(declaration["kind"], vector["label"])
    daemon_value = _vector_daemon_value(vector)

    expected = {
        name: daemon_value if value == DAEMON_VALUE else value
        for name, value in vector["headers"].items()
    }

    headers = pilot_signing.signed_headers(
        declaration, key, body=vector["body"].encode(), timestamp=vector["timestamp"]
    )

    assert headers == expected, f"{vector['name']} produced the headers {headers}"
    assert key.daemon_value == daemon_value, (
        f"{vector['name']}: the daemon is given {key.daemon_value!r}, not the vector's half"
    )


def test_each_run_generates_fresh_keys_and_hands_the_daemon_its_half() -> None:
    first = pilot_signing.generate_keys(DECLARATIONS)
    second = pilot_signing.generate_keys(DECLARATIONS)

    assert set(first) == set(DECLARATIONS), f"a run generated keys for {sorted(first)}"
    assert all(first[name] != second[name] for name in DECLARATIONS), (
        "two runs generated the same key for a declaration"
    )
    given = pilot_signing.daemon_secrets(DECLARATIONS, first)
    assert set(given) == {block["secret"] for block in DECLARATIONS.values()}, (
        f"the daemon is given the secrets {sorted(given)}"
    )
    for name in ("alpha_hmac", "alpha_token"):
        assert given[DECLARATIONS[name]["secret"]] == first[name].signing.decode(), (
            f"{name}: the daemon's secret differs from the harness's key"
        )
    ed25519 = first["alpha_ed25519"]
    public = given[DECLARATIONS["alpha_ed25519"]["secret"]]
    assert ed25519.signing.hex() not in public, "the daemon is given the private seed"
    signed = pilot_signing.signed_headers(
        DECLARATIONS["alpha_ed25519"], ed25519, body=BODY, timestamp=TIMESTAMP
    )
    signature = signed["X-Synthetic-Signature-Ed25519"]
    assert _verifies(public, signature, str(TIMESTAMP).encode() + BODY), (
        "the daemon's public key does not verify the harness's signature"
    )


def test_send_time_headers_sign_the_wire_body_of_the_declared_route_only() -> None:
    families = _families()
    keys = pilot_signing.generate_keys(DECLARATIONS)
    case = _case(f"{FAMILY}_signed", SIGNED_ROUTE, FAMILY)
    held = copy.deepcopy(case)

    def headers_for(owner: Mapping[str, Any], route: Mapping[str, str]) -> dict[str, str]:
        return pilot_signing.send_time_headers(
            families,
            owner,
            method=route["method"],
            path=route["route"],
            body=BODY,
            timestamp=TIMESTAMP,
            keys=keys,
        )

    signed = headers_for(case, SIGNED_ROUTE)

    assert set(signed) == SIGNED_NAMES, f"the declared route was signed with {sorted(signed)}"
    expected: dict[str, str] = {}
    for name, declaration in DECLARATIONS.items():
        expected.update(
            pilot_signing.signed_headers(declaration, keys[name], body=BODY, timestamp=TIMESTAMP)
        )
    assert signed == expected, "the send-time headers differ from each declaration's signature"
    assert headers_for(case, UNSIGNED_ROUTE) == {}, "an undeclared route was signed"
    other = _case(f"{OTHER}_unsigned", SIGNED_ROUTE, OTHER)
    assert headers_for(other, SIGNED_ROUTE) == {}, "another family's case was signed"
    assert case == held, "signing changed the case"
    written = json.dumps(case)
    leaked = [n for n, k in keys.items() if k.signing.hex() in written or k.daemon_value in written]
    assert leaked == [], f"the case holds the key of {leaked}"


def test_a_family_file_declaring_signed_headers_loads(tmp_path: Path) -> None:
    directory = tmp_path / "family_policy"
    _write_family(
        directory,
        FAMILY,
        routes={"echo": [SIGNED_ROUTE]},
        signed_headers=copy.deepcopy(DECLARATIONS),
    )

    error = _load_error(directory)

    assert error is None, f"the loader refused a family file declaring signed headers: {error}"
    loaded = pilot_policy.load_family_policies(directory)
    assert loaded[FAMILY]["signed_headers"] == DECLARATIONS, "the loader changed the declarations"


@pytest.mark.parametrize(
    ("change", "message"),
    [
        ({"kind": "rot13"}, "unknown signing kind"),
        ({"header": ""}, "names no header"),
        ({"secret": ""}, "names no daemon secret"),
        ({"route": "POST /api/synthetic-alpha/missing"}, "signs a route outside the inventory"),
        ({"header": "Authorization"}, "sets a header the send policy classifies itself"),
        ({"timestamp_header": "X-Gobby-Signed-Stamp"}, "the send policy classifies itself"),
        ({"encoding": "base32"}, "encoded as one of"),
        ({"value": "v0="}, "into a value holding {signature}"),
        ({"retries": "3"}, "may give only"),
    ],
    ids=[
        "unknown_kind",
        "no_header",
        "no_daemon_secret",
        "route_outside_inventory",
        "credential_header",
        "policy_signed_prefix",
        "unknown_encoding",
        "value_without_signature",
        "unknown_field",
    ],
)
def test_a_malformed_signed_header_declaration_is_refused(
    tmp_path: Path, change: Mapping[str, str], message: str
) -> None:
    directory = tmp_path / "family_policy"
    declaration = {**DECLARATIONS["alpha_hmac"], **change}
    _write_family(
        directory,
        FAMILY,
        routes={"echo": [SIGNED_ROUTE]},
        signed_headers={"alpha_hmac": declaration},
    )

    error = _load_error(directory)

    assert error is not None and message in error, (
        f"the malformed declaration was refused with {error!r}, not {message!r}"
    )


def _classified_header_names() -> list[str]:
    """Every header name the send policy classifies itself, plus the forwarded-for header the
    policy admits on a backend case only, so no signer may set one on any case."""
    names = {
        *pilot_policy.CLIENT_HEADERS,
        *pilot_policy.CREDENTIAL_HEADERS,
        *pilot_policy.SELECTOR_HEADERS,
        "content-type",
        pilot_policy.SIGNED_PREFIX + "synthetic-stamp",
        "x-forwarded-for",
    }
    return sorted(names)


def test_a_signed_header_declaration_naming_a_reserved_header_or_x_forwarded_for_is_refused(
    tmp_path: Path,
) -> None:
    admitted: list[str] = []
    for field in ("header", "timestamp_header"):
        for name in _classified_header_names():
            # Spelled as a family file would write it, so the refusal must ignore case.
            spelled = "-".join(part.capitalize() for part in name.split("-"))
            directory = tmp_path / field / name
            declaration = {**DECLARATIONS["alpha_hmac"], field: spelled}
            _write_family(
                directory,
                FAMILY,
                routes={"echo": [SIGNED_ROUTE]},
                signed_headers={"alpha_hmac": declaration},
            )

            error = _load_error(directory)

            if error is None or "the signed header alpha_hmac" not in error:
                admitted.append(f"{field}={spelled}: {error!r}")

    assert admitted == [], f"the loader admitted a signed header declaration setting {admitted}"


def test_check_send_still_refuses_an_undeclared_x_forwarded_for_on_a_non_backend_case(
    tmp_path: Path,
) -> None:
    signed = dict.fromkeys(sorted(SIGNED_NAMES), "synthetic-signed-value")
    forwarded = {"X-Forwarded-For": "127.0.0.1"}
    own = _case(f"{FAMILY}_signed", SIGNED_ROUTE, FAMILY)
    plain = _case(f"{FAMILY}_plain", UNSIGNED_ROUTE, FAMILY)
    other = _case(f"{OTHER}_plain", {"method": "POST", "route": "/api/beta/echo"}, OTHER)
    templated = _case(f"{FAMILY}_templated", SIGNED_ROUTE, FAMILY)
    templated["request"]["headers"] = dict(forwarded)
    wire = "the header x-forwarded-for is not a listed override"
    sends = {
        "own_with_signed": (own, {**signed, **forwarded}, wire),
        "plain": (plain, forwarded, wire),
        "other_family": (other, forwarded, wire),
        "template": (templated, {}, "the template header X-Forwarded-For is not a listed override"),
    }

    misreported: dict[str, tuple[int, str | None]] = {}
    for label, (case, headers, message) in sends.items():
        reached, refusal = _send(tmp_path / label, case, headers)
        if reached != 0 or refusal is None or message not in refusal:
            misreported[label] = (reached, refusal)

    assert misreported == {}, (
        f"an undeclared x-forwarded-for on a non-backend case was not refused as before: "
        f"{misreported}"
    )


@pytest.mark.parametrize("form", sorted(set(pilot_policy.FORM_HEADERS.values())))
def test_a_signed_header_declaration_naming_a_credential_form_header_is_refused(
    tmp_path: Path, form: str
) -> None:
    # The policy admits a credential form header only for the credential that forges it, so a
    # declared signed name must not admit it on every case of the family.
    declaration = {**DECLARATIONS["alpha_token"], "header": form}
    _write_family(
        tmp_path,
        FAMILY,
        routes={"echo": [SIGNED_ROUTE]},
        signed_headers={"alpha_token": declaration},
    )

    error = _load_error(tmp_path)

    assert error is not None and "the signed header alpha_token sets a header" in error, (
        f"the loader admitted a signed header declaration setting {form}: {error!r}"
    )


def test_the_run_pool_signs_with_the_daemon_keys_and_registers_both_halves(
    tmp_path: Path,
) -> None:
    run_root = tmp_path / "run"
    home = run_root / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    keys = pilot_signing.generate_keys(DECLARATIONS)
    daemon = recorder_daemon_v3.RecorderDaemon(
        http_url=ORIGIN, ws_port=0, home=home, project_dir=run_root, pid=0, signer_keys=keys
    )
    registry = SecretRegistry()
    counting = _Counting()
    case = _case(f"{FAMILY}_signed", SIGNED_ROUTE, FAMILY)

    pool = pilot_send.run_pool(daemon, ORIGIN, registry, transport=counting, families=_families())
    try:
        pool.client(case).post(
            SIGNED_ROUTE["route"],
            headers={"Authorization": f"Bearer {operator}", "Content-Type": "application/json"},
            content=BODY,
        )
    finally:
        pool.close()

    assert len(counting.requests) == 1, f"{len(counting.requests)} requests reached the transport"
    missing = sorted(name for name in SIGNED_NAMES if name not in counting.requests[0].headers)
    assert missing == [], f"the run pool's request left without the signed headers {missing}"
    seed = keys["alpha_ed25519"].signing
    forms = {
        "daemon_value": keys["alpha_ed25519"].daemon_value,
        "seed_hex": seed.hex(),
        "seed_base64": base64.b64encode(seed).decode(),
        "hmac_key": keys["alpha_hmac"].daemon_value,
        "token": keys["alpha_token"].signing.decode(),
    }
    unredacted = sorted(
        label
        for label, text in forms.items()
        if text in registry.redact(f"leaked {text} here")
        or pilot_send.SIGNER_SECRET_KIND not in registry.remaining_hits(text)
    )
    assert unredacted == [], f"the run registry does not hold these key forms: {unredacted}"


@pytest.mark.parametrize(
    ("block", "message"),
    [
        ("alpha_hmac", "the signed header alpha_hmac is already declared"),
        ("beta_hmac", "names the daemon secret synthetic_alpha_hmac_secret, already declared"),
    ],
    ids=["block_name_twice", "daemon_secret_twice"],
)
def test_a_signed_header_block_and_daemon_secret_are_declared_once_across_families(
    tmp_path: Path, block: str, message: str
) -> None:
    # Keys are held by block name and delivered by secret name, so neither may repeat.
    directory = tmp_path / "family_policy"
    _write_family(
        directory,
        FAMILY,
        routes={"echo": [SIGNED_ROUTE]},
        signed_headers={"alpha_hmac": DECLARATIONS["alpha_hmac"]},
    )
    beta_route = {"method": "POST", "route": "/api/beta/echo"}
    declaration = {**DECLARATIONS["alpha_hmac"], "route": "POST /api/beta/echo"}
    _write_family(
        directory, OTHER, routes={"echo": [beta_route]}, signed_headers={block: declaration}
    )

    error = _load_error(directory)

    assert error is not None and message in error, f"refused with {error!r}, not {message!r}"


def test_check_send_admits_a_declared_signed_header_for_the_declaring_family_only(
    tmp_path: Path,
) -> None:
    # The policy admits header names; whether a signature is valid is the daemon's answer.
    signed = dict.fromkeys(sorted(SIGNED_NAMES), "synthetic-signed-value")

    own = _case(f"{FAMILY}_signed", SIGNED_ROUTE, FAMILY)
    reached, refusal = _send(tmp_path / "own", own, signed)

    assert (reached, refusal) == (1, None), f"the declared signed headers were refused: {refusal}"
    other = _case(f"{OTHER}_signed", {"method": "POST", "route": "/api/beta/echo"}, OTHER)
    reached, refusal = _send(tmp_path / "other", other, signed)
    assert reached == 0 and refusal is not None and "not a listed override" in refusal, (
        f"another family's case sent the signed headers: {refusal}"
    )
    plain = _case(f"{FAMILY}_plain", UNSIGNED_ROUTE, FAMILY)
    reached, refusal = _send(tmp_path / "plain", plain, signed)
    assert reached == 0 and refusal is not None and "not a listed override" in refusal, (
        f"an undeclared route sent the signed headers: {refusal}"
    )
    extra = {**signed, "X-Synthetic-Undeclared": "synthetic"}
    reached, refusal = _send(tmp_path / "extra", own, extra)
    # The policy reports header names lowercased, as httpx holds them.
    assert reached == 0 and refusal is not None and "x-synthetic-undeclared" in refusal.lower(), (
        f"an undeclared header was sent beside the declared ones: {refusal}"
    )


def test_the_recorder_send_signs_the_wire_body_on_the_policy_client_and_writes_no_key(
    tmp_path: Path, caplog: pytest.LogCaptureFixture
) -> None:
    home = tmp_path / "run" / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    keys = pilot_signing.generate_keys(DECLARATIONS)
    case = _case(f"{FAMILY}_signed", SIGNED_ROUTE, FAMILY)
    case["request"]["body"] = {"type": "synthetic_event", "text": "a signed send"}
    held = copy.deepcopy(case)
    counting = _Counting()
    transport = PolicyTransport(
        counting,
        case=case,
        run_root=home.parent,
        origin=ORIGIN,
        families=_families(),
        keys=keys,
    )

    with (
        caplog.at_level(logging.DEBUG),
        httpx.Client(base_url=ORIGIN, transport=transport, trust_env=False) as client,
    ):
        recorder_v3._send(
            "http",
            case,
            client,
            None,
            operator={"Authorization": f"Bearer {operator}"},
            scratch=tmp_path / "scratch",
        )

    assert len(counting.requests) == 1, f"{len(counting.requests)} requests reached the transport"
    sent = counting.requests[0]
    missing = sorted(name for name in SIGNED_NAMES if name not in sent.headers)
    assert missing == [], f"the recorder's request left without the signed headers {missing}"
    for name, declaration in DECLARATIONS.items():
        stamp = declaration.get("timestamp_header")
        timestamp = int(sent.headers[stamp]) if stamp else TIMESTAMP
        # The signature covers the bytes that left, not a re-serialization of the case body.
        expected = pilot_signing.signed_headers(
            declaration, keys[name], body=sent.content, timestamp=timestamp
        )
        received = {header: sent.headers[header] for header in expected}
        assert received == expected, f"{name} did not sign the wire body: {received}"
    assert case == held, "the send wrote into the case"
    written = json.dumps(case) + caplog.text
    held_keys = {
        name: {key.daemon_value, key.signing.hex(), key.signing.decode("latin-1")}
        for name, key in keys.items()
    }
    leaked = [name for name, texts in held_keys.items() if any(t and t in written for t in texts)]
    assert leaked == [], f"the case or the log holds the key of {leaked}"
