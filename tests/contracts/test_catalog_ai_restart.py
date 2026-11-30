"""Intra-case crash and restart contracts without a hub or a daemon process."""

from __future__ import annotations

import json
from collections.abc import Callable, Iterator
from contextlib import ExitStack, contextmanager
from dataclasses import dataclass, replace
from pathlib import Path
from typing import Any
from unittest.mock import Mock

import httpx
import pytest

from tests.contracts import corpus_v3, recorder_v3
from tests.contracts.catalog import daemon_cases
from tests.contracts.catalog.daemon_cases import CatalogRecorderDaemon
from tests.contracts.catalog.fakes.provider_http import LoopbackProvider
from tests.contracts.catalog.fakes.qdrant import Hold, HoldableProxy, QdrantContainer
from tests.contracts.http_corpus import CorpusError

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


def _load(root: Path, step: dict[str, Any]) -> list[dict[str, Any]]:
    file_name = f"{CASE}.json"
    manifest = {
        "schema_version": 3,
        "cases": [file_name],
        "families": {FAMILY: {"parity": "proxy", "origin": "python"}},
        "shared_families": [FAMILY],
    }
    case = _case([step])
    ordered = {key: case[key] for key in corpus_v3.V3_KEY_ORDER if key in case}
    (root / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
    (root / file_name).write_text(json.dumps(ordered), encoding="utf-8")
    return corpus_v3.load_cases(root)


@pytest.mark.parametrize("body", [PROVIDER, QDRANT])
def test_loader_accepts_restart_at_a_held_request(tmp_path: Path, body: dict[str, Any]) -> None:
    assert _load(tmp_path, {RESTART: body})[0]["seed"] == [{RESTART: body}]


@pytest.mark.parametrize(
    ("step", "diagnostic"),
    [
        ({"restart_typo": PROVIDER}, "seed step"),
        ({RESTART: {**PROVIDER, "count": True}}, "count"),
        ({RESTART: {**QDRANT, "timeout_seconds": 0}}, "timeout_seconds"),
        ({RESTART: {**PROVIDER, "qdrant": True}}, RESTART),
        ({RESTART: {**PROVIDER, "pid": 4321}}, RESTART),
    ],
)
def test_loader_names_the_case_for_a_bad_restart_step(
    tmp_path: Path, step: dict[str, Any], diagnostic: str
) -> None:
    with pytest.raises(CorpusError, match=rf"{CASE}.*{diagnostic}"):
        _load(tmp_path, step)


@dataclass(frozen=True)
class _Restartable(CatalogRecorderDaemon):
    restart: Callable[[CatalogRecorderDaemon, Callable[[], None]], CatalogRecorderDaemon] | None = (
        None
    )


@pytest.mark.parametrize("source", ["provider", "qdrant"])
def test_case_waits_drops_then_rebinds_for_later_seeds_answer_and_snapshot(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, source: str
) -> None:
    events: list[str] = []
    fake = Mock(spec=LoopbackProvider)
    proxy = Mock(spec=HoldableProxy)
    container = Mock(spec=QdrantContainer)
    hold = Mock(spec=Hold)
    proxy.hold.return_value = hold
    run = recorder_v3.RunDatabase("synthetic", "unused", "unused")
    new: _Restartable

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

    def restart(
        daemon: CatalogRecorderDaemon, after_stop: Callable[[], None]
    ) -> CatalogRecorderDaemon:
        assert daemon is old
        assert events[-1] == "held"
        events.append("kill")
        after_stop()
        assert events[-1] == "drop"
        events.append("restart")
        return new

    old = _Restartable(
        "http://127.0.0.1:10001",
        10002,
        tmp_path / "home",
        tmp_path,
        101,
        loopback_fakes={"embed": fake},
        qdrant_container=container,
        qdrant_proxy=proxy,
        restart=restart,
    )
    new = replace(old, http_url="http://127.0.0.1:10003", ws_port=10004, pid=102)
    fake.pending.side_effect = pending
    hold.wait_arrived.side_effect = wait_arrived
    hold.drop.side_effect = drop
    proxy.drop_holds.side_effect = drop
    monkeypatch.setattr(fake, "drop_holds", drop, raising=False)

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


def test_restart_refuses_a_pid_the_launch_did_not_start(tmp_path: Path) -> None:
    owned = CatalogRecorderDaemon("http://127.0.0.1:10001", 10002, tmp_path, tmp_path, 101)
    kill = Mock()
    drop = Mock()

    @contextmanager
    def start() -> Iterator[CatalogRecorderDaemon]:
        yield owned

    restartable_daemon = getattr(daemon_cases, "restartable_daemon", None)
    assert restartable_daemon is not None, "catalog must own the restart lifecycle"
    with restartable_daemon(start, kill) as (daemon, restart):
        foreign = replace(daemon, pid=102)
        with pytest.raises(recorder_v3.RecorderError, match=r"102.*owned|owned.*102"):
            restart(foreign, drop)
    kill.assert_not_called()
    drop.assert_not_called()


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

    restartable_daemon = getattr(daemon_cases, "restartable_daemon", None)
    assert restartable_daemon is not None, "catalog must own the restart lifecycle"
    kill = Mock()
    drop = Mock()
    with pytest.raises(RuntimeError, match="synthetic restart failure"), ExitStack() as stack:
        stack.callback(root.rmdir)
        for name in ("database", "provider", "qdrant"):
            fixtures.append(name)
            stack.callback(close_fixture, name)
        daemon, restart = stack.enter_context(restartable_daemon(start, kill))
        restart(daemon, drop)
    assert launches == [1, 2]
    assert sorted(closed) == [1, 2]
    assert fixtures == []
    assert not root.exists()
    kill.assert_called_once_with(owned)
    drop.assert_called_once_with()
