"""Contract for the isolated recorder launcher handed to a restartable case."""

from __future__ import annotations

import subprocess
from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import replace
from pathlib import Path
from types import SimpleNamespace
from typing import Any
from unittest.mock import Mock

import pytest

from tests.contracts import pilot_teardown, recorder_daemon_v3, recorder_v3_isolation
from tests.contracts.comms.fake_edge import FakeEdge
from tests.contracts.recorder_daemon_v3 import RecorderDaemon
from tests.e2e import conftest as e2e

pytestmark = pytest.mark.unit


def test_recorder_daemon_launch_defaults_and_stays_out_of_value_semantics() -> None:
    daemon = RecorderDaemon("http://127.0.0.1:10001", 10002, Path("home"), Path("root"), 101)
    assert daemon.launch is None
    launch = (Mock(spec=e2e.DaemonInstance), Mock())
    launched = replace(daemon, launch=launch)
    assert launched.launch == launch
    assert launched == daemon
    assert repr(launched) == repr(daemon)
    assert "launch=" not in repr(daemon)


def test_relaunch_reuses_the_watchdog_and_readiness_gates(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    events: list[tuple[str, int]] = []
    first = Mock(pid=101, poll=Mock(return_value=0))
    second = Mock(pid=102, poll=Mock(return_value=0))
    socket_dir = tmp_path / "sockets"
    socket_dir.mkdir()
    popen = Mock(side_effect=[first, second])
    database = Mock()

    @contextmanager
    def lifeline(pid: int, **kwargs: Any) -> Iterator[None]:
        assert kwargs["run_root"] == tmp_path
        assert kwargs["socket_dir"] == socket_dir
        events.append(("watchdog", pid))
        try:
            yield
        finally:
            events.append(("watchdog closed", pid))

    def wait_http(_port: int, *, process: Any, **_kwargs: Any) -> None:
        events.append(("http", process.pid))

    def wait_startup(_log: Path, *, process: Any) -> None:
        events.append(("notice", process.pid))

    def wait_recovery(_port: int, *, process: Any) -> None:
        events.append(("recovery", process.pid))

    monkeypatch.setattr(recorder_daemon_v3, "worktree_override_accepted", lambda _: True)
    monkeypatch.setattr(e2e, "create_host_socket_dir", lambda: socket_dir)
    monkeypatch.setattr(e2e, "build_e2e_project", Mock())
    monkeypatch.setattr(recorder_daemon_v3, "_free_port_pair", lambda: (10001, 10002))
    monkeypatch.setattr(recorder_daemon_v3, "_write_home", lambda home, **_: home / "config.yaml")
    monkeypatch.setattr(recorder_daemon_v3, "prebuild_native_bin", Mock())
    apply_schema = Mock()
    monkeypatch.setattr(recorder_daemon_v3, "_apply_schema", apply_schema)
    monkeypatch.setattr(recorder_daemon_v3, "PostgresHubDatabase", lambda _: database)
    monkeypatch.setattr(recorder_daemon_v3, "hash_password", lambda _: "synthetic hash")
    monkeypatch.setattr(recorder_daemon_v3, "_seed_rows", Mock())
    seed = Mock()
    monkeypatch.setattr(recorder_daemon_v3, "seed_runtime_config", seed)
    # The run database is a stand-in, so the effective vector URL is the one the seed wrote.
    monkeypatch.setattr(
        recorder_daemon_v3,
        "effective_vector_url",
        lambda _db: seed.call_args.kwargs["vectors_url"],
    )
    monkeypatch.setattr(recorder_daemon_v3, "ensure_local_api_key", Mock())
    monkeypatch.setattr(recorder_daemon_v3, "read_managed_signing_key", Mock())
    monkeypatch.setattr(recorder_daemon_v3, "provider_edge_variables", lambda _: {})
    monkeypatch.setattr(
        recorder_daemon_v3, "isolated_daemon_env", lambda *_a, **_k: {"RUN": "test"}
    )
    monkeypatch.setattr(
        recorder_v3_isolation,
        "subprocess",
        SimpleNamespace(Popen=popen, DEVNULL=subprocess.DEVNULL),
    )
    monkeypatch.setattr(e2e, "native_daemon_command", lambda *_: ["synthetic-launch"])
    monkeypatch.setattr(recorder_v3_isolation, "daemon_lifeline", lifeline)
    monkeypatch.setattr(e2e, "wait_for_daemon_health", wait_http)
    websocket = Mock(return_value=None)
    monkeypatch.setattr(e2e, "probe_daemon_websocket", websocket)
    monkeypatch.setattr(recorder_v3_isolation, "await_startup_notice", wait_startup)
    monkeypatch.setattr(recorder_v3_isolation, "await_restart_recovery", wait_recovery)
    monkeypatch.setattr(pilot_teardown, "stop_run_hosts", Mock())

    edge = Mock(spec=FakeEdge)
    with recorder_daemon_v3.isolated_daemon("run", "base", None, edge, run_root=tmp_path) as daemon:
        assert daemon.launch is not None
        instance, start = daemon.launch
        assert instance.process is first and daemon.pid == first.pid
        with start() as replacement:
            assert replacement is not None and replacement.process is second
            assert replacement.http_url == daemon.http_url
            assert replacement.config_path == instance.config_path
            assert replacement.env == instance.env == {"RUN": "test"}

    assert events == [
        ("watchdog", 101),
        ("http", 101),
        ("notice", 101),
        ("recovery", 101),
        ("watchdog", 102),
        ("http", 102),
        ("notice", 102),
        ("recovery", 102),
        ("watchdog closed", 102),
        ("watchdog closed", 101),
    ]
    assert websocket.call_count == popen.call_count == 2
    apply_schema.assert_called_once()
    # Each pool is closed: the seed's, and the one that reads the vector URL before each spawn.
    assert database.close.call_count == 3
