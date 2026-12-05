"""`kill_all_gobby_daemons` stops only the daemon processes of the home it is stopping.

On Dec 4, 2026 a hub backup's stop of the live daemon also ended another seat's test worker,
whose `GOBBY_HOME` was a temporary home. gdaemon starts every worker with `GOBBY_HOME` set
(`crates/gdaemon/src/lifecycle/backend/child.rs`), so a worker's environment names its home.
"""

from __future__ import annotations

import os
import signal
from pathlib import Path
from unittest.mock import MagicMock, patch

import psutil
import pytest

from gobby.cli.utils import kill_all_gobby_daemons

HTTP_PORT = 60887
WS_PORT = 60888


def _runner(
    pid: int,
    environ: dict[str, str] | Exception,
    port: int | None = None,
    status: str = psutil.CONN_LISTEN,
    ip: str = "127.0.0.1",
) -> MagicMock:
    proc = MagicMock()
    proc.pid = pid
    proc.info = {"name": "python3"}
    proc.cmdline.return_value = ["python", "-m", "gobby.runner"]
    if isinstance(environ, Exception):
        proc.environ.side_effect = environ
    else:
        proc.environ.return_value = environ
    connections = []
    if port is not None:
        conn = MagicMock()
        conn.status = status
        conn.laddr.ip = ip
        conn.laddr.port = port
        connections.append(conn)
    proc.net_connections.return_value = connections
    proc.parent.return_value = None
    return proc


def _stop(home: Path, procs: list[MagicMock], bind_host: str = "127.0.0.1") -> int:
    count, _ = _stop_with_output(home, procs, bind_host)
    return count


def _stop_with_output(
    home: Path, procs: list[MagicMock], bind_host: str = "127.0.0.1"
) -> tuple[int, list[str]]:
    config = MagicMock()
    config.daemon_port = HTTP_PORT
    config.websocket_port = WS_PORT
    config.bind_host = bind_host
    parent = MagicMock()
    parent.parent.return_value = None
    parent.pid = 1
    echo = MagicMock()
    with (
        patch.dict(os.environ, {"GOBBY_TEST_PROTECT": ""}),
        patch("gobby.cli.utils_process.load_bootstrap", return_value=config),
        patch("gobby.cli.utils.get_gobby_home", return_value=home),
        patch("gobby.cli.utils.os.getpid", return_value=10000),
        patch("gobby.cli.utils.os.getppid", return_value=10001),
        patch("gobby.cli.utils.psutil.Process", return_value=parent),
        patch("gobby.cli.utils.psutil.process_iter", return_value=procs),
        patch("gobby.runner_maintenance.write_shutdown_source"),
        patch("gobby.cli.utils.click.echo", echo),
    ):
        count = kill_all_gobby_daemons()
    return count, [str(call.args[0]) for call in echo.call_args_list]


def test_a_runner_of_another_home_is_not_stopped(tmp_path: Path) -> None:
    home = tmp_path / "home"
    other = tmp_path / "seat-test-home"
    ours = _runner(20001, {"GOBBY_HOME": str(home)})
    theirs = _runner(20002, {"GOBBY_HOME": str(other)})

    assert _stop(home, [ours, theirs]) == 1
    ours.send_signal.assert_called_once_with(signal.SIGTERM)
    theirs.send_signal.assert_not_called()


def test_a_runner_with_no_gobby_home_belongs_to_the_default_home(tmp_path: Path) -> None:
    user_home = tmp_path / "user"
    default = _runner(20003, {"HOME": str(user_home)})
    elsewhere = _runner(20004, {"HOME": str(tmp_path / "someone-else")})

    assert _stop(user_home / ".gobby", [default, elsewhere]) == 1
    default.send_signal.assert_called_once_with(signal.SIGTERM)
    elsewhere.send_signal.assert_not_called()


def test_a_runner_whose_environment_cannot_be_read_is_not_stopped(tmp_path: Path) -> None:
    hidden = _runner(20005, psutil.AccessDenied(20005))

    count, output = _stop_with_output(tmp_path / "home", [hidden])

    assert count == 0
    hidden.send_signal.assert_not_called()
    assert output == ["Not stopping gobby process 20005: its home cannot be read"]


def test_a_stopped_runner_is_named_by_pid_only(tmp_path: Path) -> None:
    home = tmp_path / "home"
    ours = _runner(20010, {"GOBBY_HOME": str(home)})

    count, output = _stop_with_output(home, [ours])

    assert count == 1
    assert output == ["Found gobby daemon (PID 20010)", "Gracefully stopped PID 20010"]


def test_a_runner_on_this_homes_port_is_stopped_without_its_environment(tmp_path: Path) -> None:
    listener = _runner(20006, psutil.AccessDenied(20006), port=HTTP_PORT)

    assert _stop(tmp_path / "home", [listener]) == 1
    listener.send_signal.assert_called_once_with(signal.SIGTERM)


def test_a_child_with_no_home_variables_takes_its_parents_home(tmp_path: Path) -> None:
    # Seen live: a worker's node child carries neither GOBBY_HOME nor HOME.
    home = tmp_path / "home"
    worker = _runner(20007, {"GOBBY_HOME": str(home)})
    child = _runner(20008, {})
    child.parent.return_value = worker
    stray = _runner(20009, {})

    assert _stop(home, [worker, child, stray]) == 2
    worker.send_signal.assert_called_once_with(signal.SIGTERM)
    child.send_signal.assert_called_once_with(signal.SIGTERM)
    stray.send_signal.assert_not_called()


def test_a_gobby_home_with_trailing_whitespace_is_another_home(tmp_path: Path) -> None:
    home = tmp_path / "home"
    theirs = _runner(20011, {"GOBBY_HOME": f"{home} "})

    assert _stop(home, [theirs]) == 0
    theirs.send_signal.assert_not_called()


@pytest.mark.parametrize(
    "environ",
    [{"GOBBY_HOME": "home"}, {"HOME": "user"}, {"GOBBY_HOME": "~/home"}],
    ids=["relative-gobby-home", "relative-home", "tilde-without-home"],
)
def test_a_home_that_depends_on_the_process_cwd_is_not_stopped(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, environ: dict[str, str]
) -> None:
    # Read from this CLI's working directory and HOME, each value names the home being stopped.
    monkeypatch.chdir(tmp_path)
    monkeypatch.setenv("HOME", str(tmp_path))
    home = tmp_path / ("user/.gobby" if "HOME" in environ else "home")
    proc = _runner(20012, environ)

    count, output = _stop_with_output(home, [proc])

    assert count == 0
    proc.send_signal.assert_not_called()
    assert output == ["Not stopping gobby process 20012: its home cannot be read"]


def test_a_tilde_gobby_home_expands_with_the_process_home(tmp_path: Path) -> None:
    user_home = tmp_path / "user"
    ours = _runner(20013, {"GOBBY_HOME": "~/.gobby-seat", "HOME": str(user_home)})

    assert _stop(user_home / ".gobby-seat", [ours]) == 1
    ours.send_signal.assert_called_once_with(signal.SIGTERM)


def test_an_established_connection_on_this_homes_port_is_not_ownership(tmp_path: Path) -> None:
    other = tmp_path / "seat-test-home"
    client = _runner(
        20014, {"GOBBY_HOME": str(other)}, port=HTTP_PORT, status=psutil.CONN_ESTABLISHED
    )

    assert _stop(tmp_path / "home", [client]) == 0
    client.send_signal.assert_not_called()


def test_a_listener_on_another_address_is_not_ownership(tmp_path: Path) -> None:
    other = tmp_path / "seat-test-home"
    listener = _runner(20015, {"GOBBY_HOME": str(other)}, port=HTTP_PORT, ip="10.0.0.5")

    assert _stop(tmp_path / "home", [listener]) == 0
    listener.send_signal.assert_not_called()


def test_a_localhost_bind_host_owns_the_loopback_listener(tmp_path: Path) -> None:
    listener = _runner(20016, psutil.AccessDenied(20016), port=WS_PORT)

    assert _stop(tmp_path / "home", [listener], bind_host="localhost") == 1
    listener.send_signal.assert_called_once_with(signal.SIGTERM)
