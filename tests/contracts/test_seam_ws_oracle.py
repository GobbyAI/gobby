"""Observe the public WebSocket wire against the isolated Python-backed pair."""

from __future__ import annotations

import ipaddress
import json
import re
import socket
from collections.abc import Iterator, Mapping
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import urlsplit
from uuid import UUID

import httpx
import psutil
import pytest
from websockets.exceptions import ConnectionClosed, InvalidStatus
from websockets.sync.client import ClientConnection, connect

from gobby.storage.auth import hash_token
from gobby.storage.hub.postgres import PostgresHubDatabase
from tests.contracts.pilot_replay import provider_edge
from tests.contracts.recorder_daemon_v3 import RecorderDaemon, own_run_daemon
from tests.contracts.recorder_v3 import RunDatabase
from tests.contracts.recorder_v3_credentials import RecipeContext, credential_headers
from tests.contracts.recorder_v3_redact import SecretRegistry
from tests.contracts.recorder_v3_seeds import apply_case_seeds

pytestmark = pytest.mark.integration

GOLDENS = Path(__file__).resolve().parents[1] / "fixtures" / "seam_ws"
RECEIVE_TIMEOUT = 10.0  # Existing isolated public WebSocket test deadline.
LOCAL_WEB_ID = re.compile(r"local-web-[0-9a-f]{8}")
ENTRY_PATHS = {"direct": "/seam-oracle", "browser": "/ws"}


@dataclass(frozen=True)
class Oracle:
    daemon: RecorderDaemon
    credentials: Mapping[str, dict[str, str]]

    def dial(
        self,
        entry: str,
        path: str,
        credential: str,
        *,
        host: str = "localhost",
        source: str | None = None,
    ) -> ClientConnection:
        port = self.daemon.ws_port if entry == "direct" else urlsplit(self.daemon.http_url).port
        assert port is not None
        # The destination is always the isolated local listener. The URI supplies only HTTP Host.
        transport = socket.create_connection(
            ("127.0.0.1", port),
            timeout=RECEIVE_TIMEOUT,
            source_address=(source, 0) if source else None,
        )
        try:
            return connect(
                f"ws://{host}:{port}{path}",
                sock=transport,
                proxy=None,
                additional_headers=self.credentials[credential],
                open_timeout=RECEIVE_TIMEOUT,
            )
        except BaseException:
            transport.close()
            raise


def local_non_loopback_address() -> str:
    for addresses in psutil.net_if_addrs().values():
        for address in addresses:
            if address.family == socket.AF_INET:
                ipv4 = ipaddress.IPv4Address(address.address)
                if not ipv4.is_loopback:
                    return str(ipv4)
    pytest.fail("the peer-address oracle requires a local non-loopback IPv4 address")


def expire_cookie(run: RunDatabase, headers: Mapping[str, str]) -> None:
    token = headers["Cookie"].removeprefix("gobby_session=")
    with run.connect() as connection:
        row = connection.execute(
            "UPDATE auth_sessions SET expires_at = '2000-01-01T00:00:00+00:00' "
            "WHERE token_hash = %s RETURNING token_hash",
            (hash_token(token),),
        ).fetchone()
    assert row is not None, "fixture must expire a real session"


def oracle_credentials(daemon: RecorderDaemon, run: RunDatabase) -> dict[str, dict[str, str]]:
    seed = {
        "name": "seam_ws_transport",
        "seed": [
            {"project": {}},
            {"principal": {"kind": "session", "label": "caller", "agent": "synthetic-ws"}},
        ],
    }
    database = PostgresHubDatabase(run.url)
    try:
        seeded = apply_case_seeds(
            seed, database=database, run_root=daemon.project_dir, run_token="seam-ws"
        )
    finally:
        database.close()
    with httpx.Client(base_url=daemon.http_url, timeout=RECEIVE_TIMEOUT) as client:
        recipe = RecipeContext(
            run_home=daemon.home,
            client=client,
            operator=daemon.operator_token(),
            registry=SecretRegistry(),
            principals=seeded.principals,
            project_id=seeded.project_id or "",
        )
        credentials = {
            "none": {},
            "wrong_scheme": {"Authorization": "Basic fixture"},
            "invalid_bearer": {"Authorization": "Bearer invalid-fixture"},
            "api_key": credential_headers("operator", context=recipe),
            "cookie": credential_headers("cookie:live", context=recipe),
            "expired_cookie": credential_headers("cookie:expired", context=recipe),
            "testing_cookie": credential_headers("browser:caller", context=recipe),
            "break_glass": credential_headers("break_glass", context=recipe),
            "agent_token": credential_headers("session:caller", context=recipe),
            "machine_key_selector": credential_headers("machine:bootstrap", context=recipe),
        }
    session_id = seeded.principals["caller"].session_id
    assert session_id is not None
    credentials["machine_key_selector"]["X-Gobby-Session-Id"] = session_id
    expire_cookie(run, credentials["expired_cookie"])
    return credentials


@pytest.fixture(scope="module")
def oracle(tmp_path_factory: pytest.TempPathFactory) -> Iterator[Oracle]:
    root = tmp_path_factory.mktemp("seam-ws-oracle")
    with (
        provider_edge(root) as edge,
        own_run_daemon(startup={"break_glass": True}, edge=edge) as (run, daemon),
    ):
        yield Oracle(daemon, oracle_credentials(daemon, run))


def welcome_text(message: str | bytes, entry: str) -> str:
    assert isinstance(message, str)
    frame = json.loads(message)
    assert list(frame) == ["type", "client_id", "user_id", "latency", "conversation_ids"]
    assert frame["type"] == "connection_established"
    assert UUID(frame["client_id"]).version == 4
    assert isinstance(frame["latency"], float) and frame["latency"] == 0.0
    assert frame["conversation_ids"] == []
    recorded = message.replace(frame["client_id"], "@client_id@")
    if entry == "browser":
        assert LOCAL_WEB_ID.fullmatch(frame["user_id"])
        return recorded.replace(frame["user_id"], "@local_web_id@")
    assert UUID(frame["user_id"])
    return recorded.replace(frame["user_id"], "@api_key_user@")


def entry_observation(
    oracle: Oracle,
    entry: str,
    path: str,
    credential: str,
    *,
    host: str = "localhost",
    source: str | None = None,
) -> dict[str, object]:
    response: dict[str, object]
    try:
        with oracle.dial(entry, path, credential, host=host, source=source) as websocket:
            first = websocket.recv(timeout=RECEIVE_TIMEOUT)
            response = {"status": 101, "welcome": welcome_text(first, entry)}
    except InvalidStatus as refused:
        response = {"status": refused.response.status_code, "body": refused.response.body.decode()}
    except ConnectionClosed as closed:
        assert closed.rcvd is not None, "a refused upgrade must send a close frame"
        response = {
            "status": 101,
            "close": {"code": closed.rcvd.code, "reason": closed.rcvd.reason},
        }
    return {"entry": entry, "path": path, "credential": credential, **response}


def test_python_entry_matrix(oracle: Oracle) -> None:
    expected = json.loads((GOLDENS / "transport.json").read_text(encoding="utf-8"))
    observations = {
        f"{entry}_{credential}": entry_observation(oracle, entry, path, credential)
        for entry, path in ENTRY_PATHS.items()
        for credential in oracle.credentials
    }
    observations.update(
        browser_subpath=entry_observation(oracle, "browser", "/ws/nested", "api_key"),
        testing_cookie_subpath=entry_observation(oracle, "browser", "/ws/nested", "testing_cookie"),
        testing_cookie_non_loopback_host=entry_observation(
            oracle, "browser", "/ws", "testing_cookie", host="other.invalid"
        ),
        testing_cookie_non_loopback_peer=entry_observation(
            oracle, "browser", "/ws", "testing_cookie", source=local_non_loopback_address()
        ),
    )
    assert observations == expected, json.dumps(observations, indent=2)


def exchange_frames(
    oracle: Oracle, entry: str, credential: str, frames: list[str], reply_count: int
) -> tuple[str, list[str | bytes]]:
    with oracle.dial(entry, ENTRY_PATHS[entry], credential) as websocket:
        welcome = welcome_text(websocket.recv(timeout=RECEIVE_TIMEOUT), entry)
        for frame in frames:
            websocket.send(frame)
        replies = [websocket.recv(timeout=RECEIVE_TIMEOUT) for _ in range(reply_count)]
    return welcome, replies


def test_python_message_recordings(oracle: Oracle) -> None:
    labels = {
        "browser:caller": "testing_cookie",
        "machine:bootstrap": "machine_key_selector",
        "operator": "api_key",
    }
    paths = sorted(GOLDENS.glob("frame_*.json"))
    assert paths, "missing the v3 WS frame recordings"
    for path in paths:
        case = json.loads(path.read_text(encoding="utf-8"))
        for entry in ENTRY_PATHS:
            credential = case["credential"]
            if entry == "direct" and credential in {"browser:caller", "machine:bootstrap"}:
                continue
            frames = case["invocation"]["frames"]
            reply_count = len(case["response"])
            welcome, replies = exchange_frames(
                oracle, entry, labels[credential], frames, reply_count
            )
            assert replies == case["response"], (entry, case["name"], replies)
            if credential == "machine:bootstrap":
                assert (welcome, replies) == exchange_frames(
                    oracle, entry, "api_key", frames, reply_count
                )
