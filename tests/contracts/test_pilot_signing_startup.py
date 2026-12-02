"""The run's signer keys reach the isolated daemon through its own startup secrets.

The startup applier the recorder's isolated daemon runs is driven against the test hub with a
synthetic family; what the hub's secret store then holds must verify the headers the run's
sender signs. Requests go into a counting transport, so nothing opens a socket.
"""

from __future__ import annotations

import base64
import hashlib
import hmac
import secrets
from pathlib import Path
from typing import Any

import httpx
import pytest
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey

from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.secrets import SecretStore
from tests.contracts import recorder_daemon_v3
from tests.contracts.pilot_send import run_pool
from tests.contracts.recorder_v3_redact import SecretRegistry

pytestmark = pytest.mark.integration

ORIGIN = "http://127.0.0.1:47304"
FAMILY = "synthetic_gamma"
ROUTE = "/api/synthetic-gamma/echo"
BODY = b'{"type":"synthetic_event","text":"a signed startup send"}'
UNSIGNED_SECRET = "synthetic_gamma_unsigned_secret"
DECLARATIONS: dict[str, dict[str, Any]] = {
    "gamma_hmac": {
        "route": f"POST {ROUTE}",
        "secret": "synthetic_gamma_hmac_secret",
        "kind": "hmac_sha256",
        "header": "X-Synthetic-Gamma-Signature",
        "timestamp_header": "X-Synthetic-Gamma-Timestamp",
        "signs": "v0:{timestamp}:{body}",
        "value": "v0={signature}",
        "encoding": "base64",
    },
    "gamma_ed25519": {
        "route": f"POST {ROUTE}",
        "secret": "synthetic_gamma_ed25519_public_key",
        "kind": "ed25519",
        "header": "X-Synthetic-Gamma-Ed25519",
        "timestamp_header": "X-Synthetic-Gamma-Ed25519-Timestamp",
        "signs": "{timestamp}{body}",
        "value": "{signature}",
        "encoding": "hex",
    },
    "gamma_token": {
        "route": f"POST {ROUTE}",
        "secret": "synthetic_gamma_token",
        "kind": "static_token",
        "header": "X-Synthetic-Gamma-Token",
    },
}


class _Counting(httpx.BaseTransport):
    """Answers every request it receives and keeps it; it stands in for the socket."""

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
            "routes": {"echo": [{"method": "POST", "route": ROUTE}]},
            "signed_headers": DECLARATIONS,
        }
    }


def _signed_send(run_root: Path, keys: Any) -> httpx.Request:
    """Send one case of the synthetic family through the pool the recorder builds for an isolated
    daemon holding ``keys``, so the keys travel the recorder's own path to the sender."""
    home = run_root / ".gobby-home"
    home.mkdir(parents=True)
    operator = "gobby_" + secrets.token_hex(24)
    (home / "bootstrap.yaml").write_text(f"api_key: {operator}\n")
    case = {
        "name": f"{FAMILY}_signed",
        "kind": "http",
        "family": FAMILY,
        "credential": "operator",
        "request": {"method": "POST", "path": ROUTE, "query": {}, "headers": {}},
    }
    counting = _Counting()
    daemon = recorder_daemon_v3.RecorderDaemon(
        http_url=ORIGIN, ws_port=0, home=home, project_dir=run_root, pid=0, signer_keys=keys
    )
    pool = run_pool(daemon, ORIGIN, SecretRegistry(), transport=counting, families=_families())
    try:
        pool.client(case).post(
            ROUTE,
            headers={"Authorization": f"Bearer {operator}", "Content-Type": "application/json"},
            content=BODY,
        )
    finally:
        pool.close()
    assert len(counting.requests) == 1, f"{len(counting.requests)} requests reached the transport"
    return counting.requests[0]


def test_the_run_startup_gives_the_daemon_the_half_that_verifies_the_sender(
    postgres_db: PostgresHubDatabase, tmp_path: Path
) -> None:
    home = tmp_path / "home"
    home.mkdir()
    startup = {
        "secrets": [
            *(declaration["secret"] for declaration in DECLARATIONS.values()),
            UNSIGNED_SECRET,
        ]
    }

    keys, _written = recorder_daemon_v3.apply_signed_startup(
        startup,
        database=postgres_db,
        home=home,
        project_root=tmp_path / "project",
        families=_families(),
    )

    store = SecretStore(postgres_db, gobby_home=home)
    held = {name: store.get(declaration["secret"]) for name, declaration in DECLARATIONS.items()}
    assert held == {name: key.daemon_value for name, key in keys.items()}, (
        "the daemon's startup secrets differ from the run's signer keys"
    )
    unsigned = store.get(UNSIGNED_SECRET)
    assert unsigned and unsigned not in held.values(), "an undeclared secret got a signer key"

    sent = _signed_send(tmp_path / "run", keys)

    stamp = sent.headers["X-Synthetic-Gamma-Timestamp"]
    digest = hmac.new(
        str(held["gamma_hmac"]).encode(), f"v0:{stamp}:".encode() + sent.content, hashlib.sha256
    ).digest()
    assert sent.headers["X-Synthetic-Gamma-Signature"] == "v0=" + base64.b64encode(digest).decode()
    public = Ed25519PublicKey.from_public_bytes(bytes.fromhex(str(held["gamma_ed25519"])))
    ed_stamp = sent.headers["X-Synthetic-Gamma-Ed25519-Timestamp"]
    # verify raises InvalidSignature unless the daemon's public key verifies the signature.
    public.verify(
        bytes.fromhex(sent.headers["X-Synthetic-Gamma-Ed25519"]), ed_stamp.encode() + sent.content
    )
    assert sent.headers["X-Synthetic-Gamma-Token"] == held["gamma_token"]
