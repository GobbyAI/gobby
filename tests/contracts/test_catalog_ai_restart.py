"""Intra-case crash and restart contracts without a hub or a daemon process."""

from __future__ import annotations

import json
from collections.abc import Iterator
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager
from dataclasses import replace
from pathlib import Path
from typing import Any
from unittest.mock import Mock

import httpx
import psutil
import pytest

from tests.contracts import corpus_v3, recorder_v3
from tests.contracts.catalog import daemon_cases, daemon_restart
from tests.contracts.catalog.daemon_cases import CatalogRecorderDaemon
from tests.contracts.catalog.fakes.provider_http import LoopbackProvider, ScriptedReply
from tests.contracts.catalog.fakes.qdrant import Hold, HoldableProxy, QdrantContainer
from tests.contracts.http_corpus import CorpusError
from tests.contracts.recorder_v3_seeds import wait_held

pytestmark = pytest.mark.unit

CASE = "synthetic_catalog_restart"
FAMILY = "catalog_ai"
RESTART = "restart_daemon"
HOLD = {"method": "POST", "path_prefix": "/work", "nth": 2}
PROVIDER = {"fake": "embed", "count": 2, "timeout_seconds": 1}
QDRANT = {"qdrant": True, "timeout_seconds": 1}


def _case(seed: list[dict[str, Any]]) -> dict[str, Any]:
    return {
        "schema_version": 3,
        "name": CASE,
        "kind": "http",
        "family": FAMILY,
        "backend": "up",
        "credential": "none",
        "ledger_key": "HTTP GET /case",
        "request": {"method": "GET", "path": "/case", "query": {}, "headers": {}, "body": None},
        "response": {"status": 200, "headers": {"content-type": "application/json"}, "body": {}},
        "mask": [],
        "seed": seed,
    }


def _load(root: Path, step: dict[str, Any], *, own: bool = True) -> list[dict[str, Any]]:
    file_name = f"{CASE}.json"
    manifest = {
        "schema_version": 3,
        "cases": [file_name],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
    }
    case = _case([step])
    if own:
        case["daemon"] = "own"
    ordered = {key: case[key] for key in corpus_v3.V3_KEY_ORDER if key in case}
    (root / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
    (root / file_name).write_text(json.dumps(ordered), encoding="utf-8")
    return corpus_v3.load_cases(root)


@pytest.mark.parametrize("body", [PROVIDER, QDRANT])
def test_loader_accepts_restart_at_a_held_request(tmp_path: Path, body: dict[str, Any]) -> None:
    assert _load(tmp_path, {RESTART: body})[0]["seed"] == [{RESTART: body}]


def test_loader_requires_a_restart_case_to_declare_its_own_daemon(tmp_path: Path) -> None:
    with pytest.raises(CorpusError, match=rf"{CASE}.*{RESTART}.*daemon.*own"):
        _load(tmp_path, {RESTART: PROVIDER}, own=False)


@pytest.mark.parametrize("body", [PROVIDER, QDRANT])
def test_restart_timeout_is_capped_at_thirty_seconds(body: dict[str, Any]) -> None:
    assert daemon_restart.restart_problem({**body, "timeout_seconds": 30}) is None
    problem = daemon_restart.restart_problem({**body, "timeout_seconds": 30.01})
    assert problem is not None and "timeout_seconds" in problem and "30" in problem


@pytest.mark.parametrize(
    ("step", "diagnostic"),
    [
        ({"restart_typo": PROVIDER}, "seed step"),
        ({RESTART: {**PROVIDER, "count": True}}, "count"),
        ({RESTART: {**QDRANT, "timeout_seconds": 0}}, "timeout_seconds"),
        ({RESTART: {**QDRANT, "timeout_seconds": 10**100}}, "timeout_seconds"),
        ({RESTART: {**PROVIDER, "qdrant": True}}, RESTART),
        ({RESTART: {**PROVIDER, "pid": 4321}}, RESTART),
    ],
)
def test_loader_names_the_case_for_a_bad_restart_step(
    tmp_path: Path, step: dict[str, Any], diagnostic: str
) -> None:
    with pytest.raises(CorpusError, match=rf"{CASE}.*{diagnostic}"):
        _load(tmp_path, step)


class _CaseCarryingTransport(httpx.MockTransport):
    """A transport that names some other case, which the restart step must not read."""

    def __init__(self, case: dict[str, Any]) -> None:
        super().__init__(lambda request: httpx.Response(500))
        self._case = case


@pytest.mark.parametrize("transport_case", [None, "landed"])
def test_restart_reads_the_case_from_its_binding_not_the_client_transport(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, transport_case: str | None
) -> None:
    pilot = _case([{RESTART: PROVIDER}])
    pilot["credential"] = "operator_cookie"
    wait = Mock(side_effect=AssertionError("restart reached the hold wait"))
    monkeypatch.setattr(daemon_restart, "wait_held", wait)
    transport: httpx.BaseTransport
    if transport_case is None:
        transport = httpx.MockTransport(lambda request: httpx.Response(500))
    else:
        transport = _CaseCarryingTransport(_case([]))
    daemon = CatalogRecorderDaemon("http://127.0.0.1:10001", 10002, tmp_path, tmp_path, 101)
    with httpx.Client(transport=transport) as client, ExitStack() as cleanup:
        binding = daemon_restart.CaseBinding(daemon, client, pilot)
        client_for = Mock(side_effect=AssertionError("restart rebound the client"))
        with pytest.raises(recorder_v3.RecorderError, match=rf"{RESTART}.*pilot.prepared"):
            daemon_restart.case_seed_step(pilot["seed"][0], binding, cleanup, client_for)
    wait.assert_not_called()
    client_for.assert_not_called()


def test_restart_refuses_a_pilot_prepared_case_before_waiting(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    case = _case([{RESTART: PROVIDER}])
    case["daemon"] = "own"
    case["credential"] = "operator_cookie"
    wait = Mock(side_effect=AssertionError("restart reached the hold wait"))
    monkeypatch.setattr(daemon_restart, "wait_held", wait)
    run = recorder_v3.RunDatabase("synthetic", "unused", "unused")
    daemon = CatalogRecorderDaemon("http://127.0.0.1:10001", 10002, tmp_path, tmp_path, 101)
    with pytest.raises(recorder_v3.RecorderError, match=rf"{RESTART}.*pilot.prepared"):
        recorder_v3._run_case(run, daemon, case, operator={}, scratch=tmp_path)
    wait.assert_not_called()


@pytest.mark.parametrize("source", ["provider", "qdrant"])
def test_case_waits_drops_then_rebinds_for_later_seeds_answer_and_snapshot(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, source: str
) -> None:
    events: list[str] = []
    fake = LoopbackProvider("embed", [])
    proxy = Mock(spec=HoldableProxy)
    container = Mock(spec=QdrantContainer)
    hold = Mock(spec=Hold)
    proxy.hold.return_value = hold
    run = recorder_v3.RunDatabase("synthetic", "unused", "unused")

    def pending() -> list[int]:
        assert events[-1] == "start seed"
        events.append("held")
        return [1, 2]

    def wait_arrived(timeout: float) -> bool:
        assert 0 < timeout <= 1
        return bool(pending())

    def drop() -> None:
        if events[-1] != "kill":
            assert events[-1] in {"start seed", "snapshot"}
            return
        events.append("drop")

    def kill(daemon: CatalogRecorderDaemon) -> None:
        assert daemon is old
        assert events[-1] == "held"
        events.append("kill")

    @contextmanager
    def relaunch(daemon: CatalogRecorderDaemon) -> Iterator[CatalogRecorderDaemon]:
        assert daemon is old
        assert events[-1] == "drop"
        events.append("restart")
        yield new

    old = CatalogRecorderDaemon(
        "http://127.0.0.1:10001",
        10002,
        tmp_path / "home",
        tmp_path,
        101,
        loopback_fakes={"embed": fake},
        qdrant_container=container,
        qdrant_proxy=proxy,
    )
    new = replace(old, http_url="http://127.0.0.1:10003", ws_port=10004, pid=102)
    monkeypatch.setattr(fake, "pending", pending)
    hold.wait_arrived.side_effect = wait_arrived
    proxy.wait_held.side_effect = hold.wait_arrived
    proxy.drop_holds.side_effect = drop
    monkeypatch.setattr(fake, "drop_holds", drop)
    monkeypatch.setattr(daemon_restart, "_kill_launch", kill)
    monkeypatch.setattr(daemon_restart, "_relaunch", relaunch)

    def send_seed(client: httpx.Client, step: dict[str, Any], **_kwargs: Any) -> dict[str, str]:
        if step["path"] == "/start":
            if source == "qdrant":
                proxy.hold.assert_called_once_with("POST", "/work", nth=2)
            assert str(client.base_url).rstrip("/") == old.http_url
            events.append("start seed")
        else:
            assert str(client.base_url).rstrip("/") == new.http_url
            events.append("resume seed")
        return {}

    def send(
        _kind: str,
        _case: dict[str, Any],
        client: httpx.Client,
        daemon: CatalogRecorderDaemon,
        **_kwargs: Any,
    ) -> dict[str, Any]:
        assert daemon is new
        assert str(client.base_url).rstrip("/") == new.http_url
        events.append("answer")
        return {"status": 200, "headers": {"content-type": "application/json"}, "body": {}}

    def capture(daemon: CatalogRecorderDaemon, *_args: Any, **_kwargs: Any) -> Mock:
        assert daemon is new
        assert daemon.home == old.home and daemon.project_dir == old.project_dir
        assert daemon.loopback_fakes is old.loopback_fakes
        assert daemon.qdrant_container is container and daemon.qdrant_proxy is proxy

        def drain() -> list[dict[str, str]]:
            assert events[-1] == "answer"
            events.append("snapshot")
            return [{"state": "restarted"}]

        return Mock(drain=Mock(side_effect=drain))

    monkeypatch.setattr(recorder_v3, "send_seed_http", send_seed)
    monkeypatch.setattr(recorder_v3, "_send", send)
    monkeypatch.setattr(recorder_v3, "check_after_activation", Mock())
    monkeypatch.setattr(daemon_cases, "qdrant_state_capture", capture)
    case = _case(
        [
            *([{"hold_qdrant": HOLD}] if source == "qdrant" else []),
            {"http": {"path": "/start"}},
            {RESTART: QDRANT if source == "qdrant" else PROVIDER},
            {"http": {"path": "/resume"}},
        ]
    )
    case["side_effects"] = [{"channel": "qdrant_state", "match": {}}]
    result, _ = recorder_v3._run_case(run, old, case, operator={}, scratch=tmp_path)
    assert result.side_effects == [[{"state": "restarted"}]]
    assert events == [
        "start seed",
        "held",
        "kill",
        "drop",
        "restart",
        "resume seed",
        "answer",
        "snapshot",
    ]


def test_dropping_a_provider_hold_keeps_the_fake_running() -> None:
    replies = [ScriptedReply("GET", "/work", hold=True), ScriptedReply("GET", "/work")]
    with (
        LoopbackProvider("embed", replies) as fake,
        ThreadPoolExecutor(max_workers=1) as worker,
        httpx.Client(base_url=fake.base_url, trust_env=False, timeout=5) as client,
    ):
        request = worker.submit(client.get, "/work")
        try:
            wait_held({**PROVIDER, "count": 1, "timeout_seconds": 5}, {"embed": fake})
            assert not request.done()
        finally:
            fake.drop_holds()
        with pytest.raises(httpx.RemoteProtocolError):
            request.result(timeout=5)
        assert fake.pending() == []
        assert client.get("/work").status_code == 200


def test_restart_refuses_a_pid_the_launch_did_not_start(tmp_path: Path) -> None:
    owned = CatalogRecorderDaemon("http://127.0.0.1:10001", 10002, tmp_path, tmp_path, 101)
    kill = Mock()
    drop = Mock()
    start = Mock()

    with daemon_restart.restartable_daemon(owned, start, kill) as restart:
        foreign = replace(owned, pid=102)
        with pytest.raises(recorder_v3.RecorderError, match=r"102.*owned|owned.*102"):
            restart(foreign, drop)
    kill.assert_not_called()
    drop.assert_not_called()
    start.assert_not_called()


def test_crash_refuses_a_resource_tracker_before_killing(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    root = Mock(pid=101)
    root.cmdline.return_value = ["python", "-m", "gobby.runner"]
    worker = Mock(pid=102)
    worker.cmdline.return_value = ["python", "-c", "run_worker()"]
    tracker = Mock(pid=103)
    tracker.cmdline.return_value = [
        "python",
        "-c",
        "from multiprocessing.resource_tracker import main",
    ]
    root.children.return_value = [worker, tracker]
    monkeypatch.setattr(psutil, "Process", Mock(return_value=root))
    monkeypatch.setattr(psutil, "wait_procs", Mock(return_value=([], [])))
    instance = Mock()
    instance.process.pid = root.pid
    instance.process.poll.return_value = None
    owned = CatalogRecorderDaemon(
        "http://127.0.0.1:10001", 10002, tmp_path, tmp_path, root.pid, launch=(instance, Mock())
    )

    with pytest.raises(AssertionError, match=r"resource tracker.*103"):
        daemon_restart._kill_launch(owned)

    root.children.assert_called_once_with(recursive=True)
    for process in (root, worker, tracker):
        process.kill.assert_not_called()


def test_failed_restart_unwinds_the_run_and_its_fixtures(tmp_path: Path) -> None:
    root = tmp_path / "run"
    root.mkdir()
    fixtures: list[str] = []
    launches: list[int] = []
    closed: list[int] = []
    owned = CatalogRecorderDaemon("http://127.0.0.1:10001", 10002, root / "home", root, 101)

    @contextmanager
    def start() -> Iterator[CatalogRecorderDaemon]:
        launch = len(launches) + 1
        launches.append(launch)
        try:
            assert root.is_dir()
            assert fixtures == ["database", "provider", "qdrant"]
            if launch == 2:
                raise RuntimeError("synthetic restart failure")
            yield owned
        finally:
            closed.append(launch)

    def close_fixture(name: str) -> None:
        fixtures.remove(name)

    kill = Mock()
    drop = Mock()
    with pytest.raises(RuntimeError, match="synthetic restart failure"), ExitStack() as stack:
        stack.callback(root.rmdir)
        for name in ("database", "provider", "qdrant"):
            fixtures.append(name)
            stack.callback(close_fixture, name)
        daemon = stack.enter_context(start())
        restart = stack.enter_context(daemon_restart.restartable_daemon(daemon, start, kill))
        restart(daemon, drop)
    assert launches == [1, 2]
    assert sorted(closed) == [1, 2]
    assert fixtures == []
    assert not root.exists()
    kill.assert_called_once_with(owned)
    drop.assert_called_once_with()
