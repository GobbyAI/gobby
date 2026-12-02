"""The CLI child reaches providers only through the run's provider edge.

A CLI verb that calls a language model or an embedding provider runs inside the sealed CLI home.
Its child gets the run's edge as its HTTPS and HTTP proxy, with the edge's test authority as its
trust root, while the loopback hosts (the run's daemon and the test hub) stay direct. A request
the edge's scripts answer is a ``provider_edge`` capture of the case, as it is for an HTTP case;
a request to a host no edge script answers fails the case closed, naming it. Only the child's own
requests count: one the run's daemon sends through the same edge while the child runs is never
blamed on the child.

The probes are venv-interpreter scripts standing in for the gobby entry point. Each checks for a
proxy first and exits before any connection when it has none, so no probe ever reaches a real
network. They print the edge variable names they see, never a value.
"""

from __future__ import annotations

import json
import os
import ssl
import threading
import time
from collections.abc import Iterator
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from uuid import uuid4

import httpx
import pytest

from scripts.parity_waivers import PASSED
from tests.contracts import recorder_v3, recorder_v3_cli
from tests.contracts.comms.fake_edge import EDGE_DIR, FakeEdge
from tests.contracts.recorder_daemon_v3 import recorder_daemon
from tests.contracts.recorder_v3 import RunDatabase
from tests.contracts.recorder_v3_cli import CliProviderEdgeError
from tests.contracts.recorder_v3_cli_fixtures import SYNTHETIC_ONLY_KEY
from tests.contracts.recorder_v3_support import ProviderEdgeCapture
from tests.fixtures.hub_guard import harness_database_name

pytestmark = pytest.mark.unit

FAMILY_DAEMON_URL = "http://127.0.0.1:61234"
HUB = "postgresql://gobby_test:gobby_test@127.0.0.1:60892"
# The variables a CLI child reads its proxy and trust root from: the proxies in both spellings,
# the loopback exemption in both spellings, and the trust root as the standard library, httpx and
# requests read it. The Rust sealed observer names the same set.
EDGE_VARIABLES = frozenset(
    {
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "NO_PROXY",
        "no_proxy",
        "SSL_CERT_FILE",
        "REQUESTS_CA_BUNDLE",
    }
)
PROXY_VARIABLES = ("HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy")
CA_VARIABLES = ("SSL_CERT_FILE", "REQUESTS_CA_BUNDLE")
LOOPBACK = frozenset({"127.0.0.1", "localhost", "::1"})
# No edge script names this host, so a request to it has no scripted reply.
UNSCRIPTED_HOST = "unscripted-provider.invalid"
PROVIDER_PATH = "/v1/probe"
LOOPBACK_PATH = "/loopback-probe"
# Stands in for the gobby entry point. It names the edge variables it sees, says whether both
# trust-root variables name the expected authority, and, only when it has a proxy, calls its
# daemon URL directly (when asked) and then POSTs to the provider host through the proxy.
PROBE = """#!@PYTHON@ -I
import os
import sys
import urllib.error
import urllib.request

NAMES = @NAMES@
print("names=" + ",".join(sorted(name for name in NAMES if name in os.environ)))
trust = {os.environ.get(name) for name in ("SSL_CERT_FILE", "REQUESTS_CA_BUNDLE")}
print("ca=" + ("match" if trust == {@CA@} else "differs"))
if not os.environ.get("HTTPS_PROXY"):
    sys.exit(4)
if @LOOPBACK@:
    with urllib.request.urlopen(os.environ["GOBBY_DAEMON_URL"] + "@LOOPBACK_PATH@", timeout=10):
        print("loopback=direct")
request = urllib.request.Request(
    "https://@HOST@@PROVIDER_PATH@",
    data=b'{"text": "cli probe"}',
    headers={"Content-Type": "application/json"},
    method="POST",
)
try:
    with urllib.request.urlopen(request, timeout=10) as reply:
        print("provider=" + str(reply.status))
except urllib.error.HTTPError as error:
    print("provider=" + str(error.code))
"""
# Stands in for a gobby verb that calls no provider. It marks that it started, then waits (for at
# most HANDSHAKE_SECONDS) until the daemon stand-in's own request through the edge is done.
HANDSHAKE_PROBE = """#!@PYTHON@ -I
import pathlib
import time

pathlib.Path(@STARTED@).write_text("started")
done = pathlib.Path(@DONE@)
deadline = time.monotonic() + 30
while not done.exists() and time.monotonic() < deadline:
    time.sleep(0.05)
print("daemon_hit=" + ("seen" if done.exists() else "missing"))
"""
HANDSHAKE_SECONDS = 30.0


def _run_database() -> RunDatabase:
    name = harness_database_name(os.getpid(), uuid4().hex[:12])
    return RunDatabase(name=name, url=f"{HUB}/{name}", base_url=f"{HUB}/gobby_test")


def _scripted_host() -> str:
    """A host the edge's own scripts answer, read from the script files themselves."""
    hosts = sorted(
        str(host)
        for path in EDGE_DIR.glob("*.json")
        for host in json.loads(path.read_text(encoding="utf-8")).get("hosts", [])
    )
    assert hosts, f"no edge script under {EDGE_DIR} names a host"
    return hosts[0]


def _probe(tmp_path: Path, edge: FakeEdge, host: str, *, loopback: bool) -> Path:
    python = recorder_v3_cli.CHECKOUT_VENV / "bin" / "python"
    text = (
        PROBE.replace("@PYTHON@", str(python))
        .replace("@NAMES@", repr(tuple(sorted(EDGE_VARIABLES))))
        .replace("@CA@", repr(str(edge.ca_path())))
        .replace("@LOOPBACK@", repr(loopback))
        .replace("@LOOPBACK_PATH@", LOOPBACK_PATH)
        .replace("@HOST@", host)
        .replace("@PROVIDER_PATH@", PROVIDER_PATH)
    )
    path = tmp_path / "edge-probe"
    path.write_text(text)
    path.chmod(0o755)
    return path


@contextmanager
def _started_edge(root: Path) -> Iterator[FakeEdge]:
    root.mkdir(parents=True, exist_ok=True)
    edge = FakeEdge(root)
    edge.start()
    try:
        yield edge
    finally:
        edge.stop()


@contextmanager
def _loopback_daemon() -> Iterator[tuple[str, list[str]]]:
    """A loopback HTTP server standing in for the family daemon; yields its URL and the paths
    it was asked for."""
    seen: list[str] = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            seen.append(self.path)
            self.send_response(200)
            self.send_header("Content-Length", "2")
            self.end_headers()
            self.wfile.write(b"ok")

        def log_message(self, *_args: Any) -> None:
            return

    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        yield f"http://127.0.0.1:{server.server_address[1]}", seen
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def _no_http_client() -> httpx.Client:
    """A client whose every request fails the test: a cli case sends no HTTP request."""

    def refuse(request: httpx.Request) -> httpx.Response:
        raise AssertionError(f"a cli case sent {request.method} {request.url}")

    return httpx.Client(base_url="http://127.0.0.1:9", transport=httpx.MockTransport(refuse))


def _cli_case(name: str) -> dict[str, Any]:
    return {
        "name": name,
        "kind": "cli",
        "family": "cli_probe",
        "invocation": {"argv": ["status"], "stdin": None, "timeout_s": 60},
    }


def _send(tmp_path: Path, case: dict[str, Any], edge: FakeEdge, daemon_url: str) -> dict[str, Any]:
    daemon = SimpleNamespace(
        http_url=daemon_url, ws_port=61235, operator_token=lambda: f"cli-{uuid4().hex}"
    )
    with _no_http_client() as client:
        response: dict[str, Any] = recorder_v3._send(
            "cli",
            case,
            client,
            daemon,
            operator={},
            scratch=tmp_path / "scratch",
            run=_run_database(),
            edge=edge,
        )
    return response


def _stdout_value(response: dict[str, Any], prefix: str) -> list[str]:
    lines = str(response.get("stdout", "")).splitlines()
    return [line[len(prefix) :] for line in lines if line.startswith(prefix)]


def test_the_cli_env_routes_the_child_through_the_edge_and_keeps_loopback_direct(
    tmp_path: Path,
) -> None:
    sandbox = recorder_v3_cli.open_cli_sandbox(
        tmp_path / "run",
        run=_run_database(),
        daemon_url=FAMILY_DAEMON_URL,
        credential=f"cli-{uuid4().hex}",
    )
    with _started_edge(tmp_path / "edge") as edge:
        plain = recorder_v3_cli.cli_env(sandbox)
        routed = recorder_v3_cli.cli_env(sandbox, edge=edge)
        host, port = edge.address
        proxy = f"http://{host}:{port}"
        ca = str(edge.ca_path())
    assert sorted(EDGE_VARIABLES & set(plain)) == [], "a CLI child with no edge names a proxy"
    assert sorted(EDGE_VARIABLES - set(routed)) == [], "the routed CLI env lacks edge variables"
    assert {key: value for key, value in routed.items() if key not in EDGE_VARIABLES} == plain, (
        "routing the CLI child through the edge changed a variable other than the edge's"
    )
    assert [name for name in PROXY_VARIABLES if routed.get(name) != proxy] == [], (
        "a proxy variable does not name the run's edge"
    )
    for name in ("NO_PROXY", "no_proxy"):
        exempt = set(routed.get(name, "").split(","))
        assert exempt == LOOPBACK, f"{name} does not keep exactly the loopback hosts direct"
    # Compared without printing: the trust root is a path of the run's edge.
    assert [name for name in CA_VARIABLES if routed.get(name) != ca] == [], (
        "a trust-root variable does not name the edge's test authority"
    )


def test_a_cli_case_reaches_a_scripted_provider_through_the_edge_and_its_daemon_directly(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    host = _scripted_host()
    with _started_edge(tmp_path / "edge") as edge, _loopback_daemon() as (daemon_url, seen):
        probe = _probe(tmp_path, edge, host, loopback=True)
        monkeypatch.setattr(recorder_v3_cli, "CLI_ENTRY_POINT", probe)
        edge.clear()
        with ProviderEdgeCapture(edge, [host]) as capture:
            response = _send(tmp_path, _cli_case("cli_probe_scripted_provider"), edge, daemon_url)
            captured = capture.drain()
    assert _stdout_value(response, "names=") == [",".join(sorted(EDGE_VARIABLES))], response
    assert _stdout_value(response, "ca=") == ["match"], response
    assert response["exit"] == 0, response
    assert seen == [LOOPBACK_PATH], "the CLI child did not reach its daemon URL directly"
    assert [(hit["host"], hit["method"], hit["path"]) for hit in captured] == [
        (host, "POST", PROVIDER_PATH)
    ], f"the CLI child's provider request is not a provider_edge capture: {captured}"


def test_a_cli_case_whose_child_reaches_an_unscripted_provider_fails_closed_naming_the_case(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    name = "cli_probe_unscripted_provider"
    with _started_edge(tmp_path / "edge") as edge, _loopback_daemon() as (daemon_url, _seen):
        probe = _probe(tmp_path, edge, UNSCRIPTED_HOST, loopback=False)
        monkeypatch.setattr(recorder_v3_cli, "CLI_ENTRY_POINT", probe)
        with pytest.raises(CliProviderEdgeError, match=name) as refused:
            _send(tmp_path, _cli_case(name), edge, daemon_url)
    assert UNSCRIPTED_HOST in str(refused.value), "the refusal does not name the provider host"


def _handshake_probe(tmp_path: Path, started: Path, done: Path) -> Path:
    """A child that makes no provider call: it marks ``started``, waits for ``done`` and says
    whether it saw it."""
    python = recorder_v3_cli.CHECKOUT_VENV / "bin" / "python"
    path = tmp_path / "quiet-probe"
    path.write_text(
        HANDSHAKE_PROBE.replace("@PYTHON@", str(python))
        .replace("@STARTED@", repr(str(started)))
        .replace("@DONE@", repr(str(done)))
    )
    path.chmod(0o755)
    return path


def _daemon_provider_request(edge: FakeEdge, started: Path, done: Path) -> None:
    """Stand in for the family daemon: once the child has started, send one request to a host
    no edge script answers through the same edge, then let the child exit."""
    try:
        deadline = time.monotonic() + HANDSHAKE_SECONDS
        while not started.exists() and time.monotonic() < deadline:
            time.sleep(0.05)
        host, port = edge.address
        trust = ssl.create_default_context(cafile=str(edge.ca_path()))
        with httpx.Client(proxy=f"http://{host}:{port}", verify=trust, trust_env=False) as client:
            try:
                client.post(f"https://{UNSCRIPTED_HOST}{PROVIDER_PATH}", json={}, timeout=10.0)
            except httpx.HTTPError:
                pass
    finally:
        done.write_text("done")


def test_a_daemon_request_through_the_shared_edge_during_a_cli_run_is_not_blamed_on_the_child(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    name = "cli_probe_quiet_child"
    started, done = tmp_path / "child-started", tmp_path / "daemon-done"
    refused: CliProviderEdgeError | None = None
    response: dict[str, Any] = {}
    with _started_edge(tmp_path / "edge") as edge, _loopback_daemon() as (daemon_url, _seen):
        probe = _handshake_probe(tmp_path, started, done)
        monkeypatch.setattr(recorder_v3_cli, "CLI_ENTRY_POINT", probe)
        daemon = threading.Thread(
            target=_daemon_provider_request, args=(edge, started, done), daemon=True
        )
        daemon.start()
        try:
            response = _send(tmp_path, _cli_case(name), edge, daemon_url)
        except CliProviderEdgeError as error:
            refused = error
        daemon.join(timeout=HANDSHAKE_SECONDS)
        hosts = {str(hit["host"]) for hit in edge.hits()}
    assert UNSCRIPTED_HOST in hosts, "the daemon stand-in's request never reached the shared edge"
    assert refused is None, (
        f"the daemon's own provider request during the run was blamed on the CLI child: {refused}"
    )
    assert _stdout_value(response, "daemon_hit=") == ["seen"], response
    assert response["exit"] == 0, response


@pytest.mark.e2e
def test_a_recorded_cli_case_captures_and_replays_its_provider_edge_requests(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    host = _scripted_host()
    template = {
        "schema_version": 3,
        "name": "cli_probe_edge_capture",
        "kind": "cli",
        "family": "cli_probe",
        "backend": "up",
        "credential": "none",
        "ledger_key": "CLI gobby status",
        "invocation": {"argv": ["status"], "stdin": None, "timeout_s": 60},
        "side_effects": [{"channel": "provider_edge", "match": {"hosts": [host]}}],
        "mask": [],
    }
    with (
        _started_edge(tmp_path / "edge") as edge,
        recorder_v3.open_run_database() as run,
        recorder_daemon(
            base_url=run.base_url,
            database_url=run.url,
            startup={SYNTHETIC_ONLY_KEY: True},
            edge=edge,
        ) as daemon,
    ):
        monkeypatch.setattr(
            recorder_v3_cli, "CLI_ENTRY_POINT", _probe(tmp_path, edge, host, loopback=False)
        )
        operator = daemon.operator_headers()
        recorded = recorder_v3.record_template(
            run, daemon, template, operator=operator, scratch=tmp_path / "scratch", edge=edge
        )
        replayed = recorder_v3.replay_case(
            run, daemon, recorded, {}, operator=operator, scratch=tmp_path / "scratch", edge=edge
        )
    effects = recorded.get("side_effects", [])
    hits = [
        (hit["host"], hit["method"], hit["path"])
        for effect in effects
        for hit in effect.get("recorded", [])
    ]
    assert hits == [(host, "POST", PROVIDER_PATH)], (
        f"the recorded CLI case holds no provider_edge capture of its child's request: {effects}"
    )
    assert replayed.outcome == PASSED, f"the CLI case's edge capture does not replay: {replayed}"
