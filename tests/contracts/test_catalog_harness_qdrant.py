"""The disposable docker Qdrant fixture, its explicit precondition, and the holdable proxy."""

from __future__ import annotations

import json
import re
import secrets
import subprocess
from collections.abc import Iterator, Sequence
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import httpx
import pytest

from tests.contracts.catalog.fakes import qdrant
from tests.contracts.catalog.fakes.provider_http import (
    LOOPBACK_HOST,
    LoopbackProvider,
    ScriptedReply,
)
from tests.contracts.catalog.fakes.qdrant import (
    CONTAINER_PREFIX,
    DOCKER,
    FORBIDDEN_PORTS,
    QDRANT_HTTP_PORT,
    QDRANT_IMAGE,
    HoldableProxy,
    QdrantContainer,
    docker_precondition,
)

pytestmark = pytest.mark.unit

POINTS = "/collections/synthetic/points"
REPLIES = (
    ScriptedReply("GET", "/collections", body={"result": {"collections": []}, "status": "ok"}),
    ScriptedReply("PUT", POINTS, body={"result": {"status": "acknowledged"}, "status": "ok"}),
)


class _Runner:
    """A docker command runner that answers each subcommand with a fixed exit status."""

    def __init__(self, exits: dict[str, int]) -> None:
        self.exits = exits
        self.calls: list[list[str]] = []

    def __call__(self, argv: Sequence[str]) -> subprocess.CompletedProcess[str]:
        self.calls.append(list(argv))
        code = self.exits.get(argv[1], 0)
        return subprocess.CompletedProcess(list(argv), code, "", "synthetic docker failure")


def _executable(tmp_path: Path) -> Path:
    path = tmp_path / "docker"
    path.write_text("#!/bin/sh\nexit 0\n")
    path.chmod(0o755)
    return path


def _subcommands(runner: _Runner) -> list[str]:
    return [" ".join(call[1:3]) for call in runner.calls]


def test_the_image_is_pinned_by_digest() -> None:
    pinned = re.fullmatch(r"qdrant/qdrant@sha256:[0-9a-f]{64}", QDRANT_IMAGE)
    assert pinned is not None, f"the Qdrant image is not pinned by digest: {QDRANT_IMAGE!r}"


def test_the_precondition_names_a_missing_docker_binary(tmp_path: Path) -> None:
    absent = tmp_path / "absent-docker"
    runner = _Runner({})
    found = docker_precondition(docker=absent, image="synthetic@sha256:" + "0" * 64, run=runner)
    assert not found.available and str(absent) in found.reason, f"missing binary: {found}"
    assert runner.calls == [], "docker was run although its binary is missing"


def test_the_precondition_names_an_unreachable_docker_daemon(tmp_path: Path) -> None:
    runner = _Runner({"info": 1})
    found = docker_precondition(docker=_executable(tmp_path), image="synthetic", run=runner)
    assert not found.available and "daemon" in found.reason, f"daemon down: {found}"
    assert all("pull" not in call for call in runner.calls), "the precondition pulled"


def test_the_precondition_names_an_absent_image_and_never_pulls(tmp_path: Path) -> None:
    runner = _Runner({"image": 1})
    image = "synthetic@sha256:" + "1" * 64
    found = docker_precondition(docker=_executable(tmp_path), image=image, run=runner)
    assert not found.available and image in found.reason, f"image absent: {found}"
    assert "image inspect" in _subcommands(runner), f"calls: {runner.calls}"
    assert all("pull" not in call for call in runner.calls), "the precondition pulled"


def test_the_precondition_holds_when_the_daemon_and_the_image_answer(tmp_path: Path) -> None:
    runner = _Runner({})
    found = docker_precondition(docker=_executable(tmp_path), image="synthetic", run=runner)
    assert found.available and found.reason == "", f"all present: {found}"
    assert _subcommands(runner)[:1] == ["info"], f"the daemon was not asked first: {runner.calls}"
    assert runner.calls[-1][1:] == ["image", "inspect", "synthetic"], f"calls: {runner.calls}"


def _docker(*args: str) -> str:
    result = subprocess.run(
        [str(DOCKER), *args], capture_output=True, text=True, timeout=60, check=False
    )
    return result.stdout.strip()


@pytest.fixture
def run_token() -> Iterator[str]:
    """A run token whose container this test removes, even if the fixture leaked it."""
    if not (precondition := docker_precondition()).available:
        pytest.skip(f"no disposable Qdrant here: {precondition.reason}")
    token = secrets.token_hex(4)
    yield token
    subprocess.run(
        [str(DOCKER), "rm", "-f", CONTAINER_PREFIX + token],
        capture_output=True,
        timeout=60,
        check=False,
    )


def _gone(name: str) -> bool:
    return _docker("ps", "-a", "--filter", f"name=^{name}$", "--format", "{{.Names}}") == ""


def test_the_container_answers_on_an_ephemeral_loopback_port_and_is_removed(
    run_token: str,
) -> None:
    with QdrantContainer(run_token=run_token) as container:
        assert container.port != 0, "the container is not listening"
        assert container.port not in FORBIDDEN_PORTS, f"port {container.port} is forbidden"
        assert container.name == CONTAINER_PREFIX + run_token, f"name: {container.name}"
        ports = json.loads(
            _docker("inspect", "--format", "{{json .NetworkSettings.Ports}}", container.name)
        )
        bindings = ports[f"{QDRANT_HTTP_PORT}/tcp"]
        assert bindings == [{"HostIp": LOOPBACK_HOST, "HostPort": str(container.port)}], bindings
        ready = httpx.get(f"{container.url}/readyz", timeout=10.0, trust_env=False)
        assert ready.status_code == 200, f"readyz answered {ready.status_code}"
    assert _gone(CONTAINER_PREFIX + run_token), "the container outlived its block"


def test_the_container_is_removed_when_its_block_raises(run_token: str) -> None:
    with pytest.raises(RuntimeError, match="synthetic failure"):
        with QdrantContainer(run_token=run_token) as container:
            assert container.port != 0, "the container is not listening"
            raise RuntimeError("synthetic failure")
    assert _gone(CONTAINER_PREFIX + run_token), "a raising block left its container"


def _client() -> httpx.Client:
    return httpx.Client(trust_env=False, timeout=10.0)


def _upstream_puts(upstream: LoopbackProvider) -> int:
    return sum(1 for entry in upstream.requests() if entry["method"] == "PUT")


def _listening(proxy: HoldableProxy, upstream: LoopbackProvider) -> None:
    assert proxy.port != 0, "the proxy is not listening"
    assert proxy.host == LOOPBACK_HOST and proxy.port != upstream.port, "the proxy is not its own"


def test_the_proxy_forwards_requests_and_logs_each_one() -> None:
    with (
        LoopbackProvider("synthetic_qdrant", REPLIES) as upstream,
        HoldableProxy(upstream.base_url) as proxy,
        _client() as client,
    ):
        _listening(proxy, upstream)
        answer = client.get(f"{proxy.base_url}/collections")
        assert answer.status_code == 200, f"the proxy answered {answer.status_code}"
        assert answer.json() == {"result": {"collections": []}, "status": "ok"}, "the body"
        assert [entry["path"] for entry in upstream.requests()] == ["/collections"], "upstream"
        assert proxy.forwarded() == [{"method": "GET", "path": "/collections", "status": 200}]


def test_a_hold_pins_the_nth_matching_request_until_released() -> None:
    with (
        LoopbackProvider("synthetic_qdrant", REPLIES) as upstream,
        HoldableProxy(upstream.base_url) as proxy,
        _client() as client,
        ThreadPoolExecutor(max_workers=1) as pool,
    ):
        _listening(proxy, upstream)
        hold = proxy.hold("PUT", POINTS, nth=2)
        assert client.put(f"{proxy.base_url}{POINTS}", json={}).status_code == 200, "first PUT"
        pending = pool.submit(client.put, f"{proxy.base_url}{POINTS}", json={})
        assert hold.wait_arrived(5.0), "the second PUT never reached the hold"
        assert client.get(f"{proxy.base_url}/collections").status_code == 200, "a GET was held"
        assert _upstream_puts(upstream) == 1, "the held PUT reached the upstream"
        hold.release()
        assert pending.result(timeout=10.0).status_code == 200, "the released PUT failed"
        assert _upstream_puts(upstream) == 2, "the released PUT never reached the upstream"


def test_a_dropped_hold_closes_the_request_without_forwarding_it() -> None:
    with (
        LoopbackProvider("synthetic_qdrant", REPLIES) as upstream,
        HoldableProxy(upstream.base_url) as proxy,
        _client() as client,
        ThreadPoolExecutor(max_workers=1) as pool,
    ):
        _listening(proxy, upstream)
        hold = proxy.hold("PUT", POINTS)
        pending = pool.submit(client.put, f"{proxy.base_url}{POINTS}", json={})
        assert hold.wait_arrived(5.0), "the PUT never reached the hold"
        hold.drop()
        with pytest.raises(httpx.TransportError):
            pending.result(timeout=10.0)
        assert _upstream_puts(upstream) == 0, "a dropped PUT reached the upstream"
        assert [entry["method"] for entry in proxy.forwarded()] == [], "a dropped PUT is logged"


def _chunks() -> Iterator[bytes]:
    yield b'{"points": '
    yield b'[{"id": 1}]}'


def test_the_proxy_forwards_a_chunked_request_body() -> None:
    with (
        LoopbackProvider("synthetic_qdrant", REPLIES) as upstream,
        HoldableProxy(upstream.base_url) as proxy,
        _client() as client,
    ):
        _listening(proxy, upstream)
        answer = client.put(f"{proxy.base_url}{POINTS}", content=_chunks())
        assert answer.status_code == 200, f"the chunked PUT answered {answer.status_code}"
        bodies = [entry["body"] for entry in upstream.requests()]
        assert bodies == [{"points": [{"id": 1}]}], f"the chunked body was not forwarded: {bodies}"


def test_a_failed_container_removal_is_reported(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    runner = _Runner({"rm": 1})
    monkeypatch.setattr(qdrant, "_run_docker", runner)
    container = QdrantContainer(run_token="synthetic", docker=_executable(tmp_path))
    refusal: str | None = None
    try:
        container.__exit__(None, None, None)
    except RuntimeError as raised:
        refusal = str(raised)
    assert ["rm", "-f", container.name] in [call[1:] for call in runner.calls], runner.calls
    assert refusal is not None, "a failed container removal was not reported"
    assert container.name in refusal, f"the report does not name the container: {refusal}"


@pytest.mark.parametrize(
    "error",
    [subprocess.TimeoutExpired(["docker", "rm"], 1.0), OSError("synthetic exec failure")],
    ids=["timeout", "exec_failure"],
)
def test_a_removal_that_cannot_run_is_reported_as_the_named_failure(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, error: Exception
) -> None:
    def failing(argv: Sequence[str]) -> subprocess.CompletedProcess[str]:
        raise error

    monkeypatch.setattr(qdrant, "_run_docker", failing)
    container = QdrantContainer(run_token="synthetic", docker=_executable(tmp_path))
    refusal: str | None = None
    try:
        container.__exit__(None, None, None)
    except RuntimeError as raised:
        refusal = str(raised)
    except (OSError, subprocess.TimeoutExpired) as raw:
        refusal = None
        assert False, f"the removal escaped as a raw {type(raw).__name__}"
    assert refusal is not None, "a removal that could not run was not reported"
    assert container.name in refusal, f"the report does not name the container: {refusal}"
