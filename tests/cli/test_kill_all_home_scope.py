"""`kill_all_gobby_daemons` stops only the daemon processes of the home it is stopping.

On Dec 4, 2026 a hub backup's stop of the live daemon also ended another seat's test worker,
whose `GOBBY_HOME` was a temporary home. gdaemon starts every worker with `GOBBY_HOME` set
(`crates/gdaemon/src/lifecycle/backend/child.rs`), so a worker's environment names its home.
"""

from __future__ import annotations

import os
import signal
import socket
from pathlib import Path
from unittest.mock import MagicMock, patch

import psutil
import pytest

from gobby.cli.utils import kill_all_gobby_daemons
from gobby.config.bootstrap import BootstrapConfig, BootstrapConfigError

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


def _stop(
    home: Path,
    procs: list[MagicMock],
    bind_host: str = "127.0.0.1",
    bootstrap: BootstrapConfig | Exception | None = None,
) -> int:
    count, _ = _stop_with_output(home, procs, bind_host, bootstrap)
    return count


def _stop_with_output(
    home: Path,
    procs: list[MagicMock],
    bind_host: str = "127.0.0.1",
    bootstrap: BootstrapConfig | Exception | None = None,
) -> tuple[int, list[str]]:
    if bootstrap is None:
        bootstrap = BootstrapConfig(
            daemon_port=HTTP_PORT, websocket_port=WS_PORT, bind_host=bind_host
        )
    if isinstance(bootstrap, Exception):
        loader = patch("gobby.cli.utils_process.load_bootstrap", side_effect=bootstrap)
    else:
        loader = patch("gobby.cli.utils_process.load_bootstrap", return_value=bootstrap)
    parent = MagicMock()
    parent.parent.return_value = None
    parent.pid = 1
    echo = MagicMock()
    with (
        patch.dict(os.environ, {"GOBBY_TEST_PROTECT": ""}),
        loader,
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


def _hidden_listener(pid: int, ip: str, port: int = HTTP_PORT) -> MagicMock:
    return _runner(pid, psutil.AccessDenied(pid), port=port, ip=ip)


@pytest.mark.parametrize(
    ("listener_ip", "stopped"),
    [("0:0:0:0:0:0:0:1", 1), ("::2", 0), ("127.0.0.1", 0)],
    ids=["same-address-other-spelling", "other-ipv6-address", "ipv4-listener"],
)
def test_an_ipv6_bind_host_owns_only_its_own_address(
    tmp_path: Path, listener_ip: str, stopped: int
) -> None:
    listener = _hidden_listener(20017, listener_ip)

    assert _stop(tmp_path / "home", [listener], bind_host="::1") == stopped


def test_a_dns_bind_host_owns_the_first_address_of_its_family(tmp_path: Path) -> None:
    # The daemon binds the first IPv4 address a non-IPv6 host resolves to (serve.rs bind_addr).
    resolved = [
        (socket.AF_INET6, socket.SOCK_STREAM, 6, "", ("fd00::5", 0, 0, 0)),
        (socket.AF_INET, socket.SOCK_STREAM, 6, "", ("10.1.2.3", 0)),
        (socket.AF_INET, socket.SOCK_STREAM, 6, "", ("10.9.9.9", 0)),
    ]
    first = _hidden_listener(20018, "10.1.2.3")
    second = _hidden_listener(20019, "10.9.9.9")
    ipv6 = _hidden_listener(20020, "fd00::5")

    with patch("gobby.cli.utils_process.socket.getaddrinfo", return_value=resolved):
        assert _stop(tmp_path / "home", [first, second, ipv6], bind_host="gobby.test") == 1

    first.send_signal.assert_called_once_with(signal.SIGTERM)
    second.send_signal.assert_not_called()
    ipv6.send_signal.assert_not_called()


def test_a_bind_host_that_does_not_resolve_proves_no_listener(tmp_path: Path) -> None:
    listener = _hidden_listener(20021, "10.1.2.3")

    with patch(
        "gobby.cli.utils_process.socket.getaddrinfo", side_effect=socket.gaierror("no name")
    ):
        assert _stop(tmp_path / "home", [listener], bind_host="gobby.test") == 0
    listener.send_signal.assert_not_called()


def test_a_listener_on_another_port_is_not_ownership(tmp_path: Path) -> None:
    listener = _hidden_listener(20022, "127.0.0.1", port=60999)

    assert _stop(tmp_path / "home", [listener]) == 0
    listener.send_signal.assert_not_called()


def test_a_failed_bootstrap_read_proves_no_listener(tmp_path: Path) -> None:
    other = tmp_path / "seat-test-home"
    foreign = _runner(20023, {"GOBBY_HOME": str(other)}, port=HTTP_PORT)

    assert _stop(tmp_path / "home", [foreign], bootstrap=BootstrapConfigError("bad")) == 0
    foreign.send_signal.assert_not_called()


def test_a_failed_bootstrap_read_still_stops_a_proven_home(tmp_path: Path) -> None:
    home = tmp_path / "home"
    ours = _runner(20024, {"GOBBY_HOME": str(home)})

    assert _stop(home, [ours], bootstrap=BootstrapConfigError("bad")) == 1
    ours.send_signal.assert_called_once_with(signal.SIGTERM)
    # With no endpoint to prove, the scan does not list the process's sockets.
    ours.net_connections.assert_not_called()


def _refused(pid: int, environ: dict[str, str] | Exception) -> MagicMock:
    proc = _runner(pid, environ)
    # macOS proc_pidinfo refusal, which process_connections raises as unavailable.
    proc.net_connections.side_effect = RuntimeError("proc_pidinfo syscall failed")
    return proc


def test_a_refused_socket_listing_falls_back_to_the_home_proof(tmp_path: Path) -> None:
    home = tmp_path / "home"
    ours = _refused(20030, {"GOBBY_HOME": str(home)})
    theirs = _refused(20031, {"GOBBY_HOME": str(tmp_path / "seat-test-home")})

    assert _stop(home, [ours, theirs]) == 1
    ours.send_signal.assert_called_once_with(signal.SIGTERM)
    theirs.send_signal.assert_not_called()


def test_a_refused_socket_listing_with_an_unreadable_home_is_named(tmp_path: Path) -> None:
    hidden = _refused(20032, psutil.AccessDenied(20032))

    count, output = _stop_with_output(tmp_path / "home", [hidden])

    assert count == 0
    hidden.send_signal.assert_not_called()
    assert output == ["Not stopping gobby process 20032: its home cannot be read"]


def test_the_default_config_owns_the_default_listener(tmp_path: Path) -> None:
    # A missing bootstrap.yaml gives the loader's default config.
    listener = _hidden_listener(20025, "127.0.0.1")

    assert _stop(tmp_path / "home", [listener], bootstrap=BootstrapConfig()) == 1
    listener.send_signal.assert_called_once_with(signal.SIGTERM)


def test_a_tilde_gobby_home_with_an_empty_home_is_not_stopped(tmp_path: Path) -> None:
    proc = _runner(20026, {"GOBBY_HOME": "~/home", "HOME": ""})

    count, output = _stop_with_output(tmp_path / "home", [proc])

    assert count == 0
    assert output == ["Not stopping gobby process 20026: its home cannot be read"]


def test_a_blank_gobby_home_falls_back_to_home(tmp_path: Path) -> None:
    user_home = tmp_path / "user"
    ours = _runner(20027, {"GOBBY_HOME": "", "HOME": str(user_home)})

    assert _stop(user_home / ".gobby", [ours]) == 1
    ours.send_signal.assert_called_once_with(signal.SIGTERM)


@pytest.mark.parametrize("blank", ["", "  "], ids=["empty", "whitespace"])
def test_a_present_blank_home_is_unproven_even_under_a_proven_parent(
    tmp_path: Path, blank: str
) -> None:
    home = tmp_path / "home"
    worker = _runner(20028, {"GOBBY_HOME": str(home)})
    child = _runner(20029, {"HOME": blank})
    child.parent.return_value = worker

    count, output = _stop_with_output(home, [child])

    assert count == 0
    child.send_signal.assert_not_called()
    assert output == ["Not stopping gobby process 20029: its home cannot be read"]
