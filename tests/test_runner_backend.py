"""Native backend bind and supervisor liveness contracts."""

import asyncio
import contextlib
import os
import sys
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import pytest

from gobby.config.bootstrap import (
    BootstrapConfig,
    FrontDoorConfig,
    FrontDoorRouteBackend,
    bootstrap_from_mapping,
    is_loopback_host,
)
from gobby.runner_backend import (
    SUPERVISOR_FD_ENV,
    BackendBind,
    backend_bind,
    require_latched_terminal_route,
    supervisor_fd,
    supervisor_write_token,
    take_supervisor_fd,
    watch_supervisor,
)
from gobby.runner_init import StartRefusal
from gobby.shutdown_intent import ShutdownIntent

pytestmark = pytest.mark.unit


@pytest.mark.parametrize("fd", [0, 123])
def test_take_supervisor_fd_consumes_environment_once(
    monkeypatch: pytest.MonkeyPatch, fd: int
) -> None:
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", None)
    monkeypatch.setenv(SUPERVISOR_FD_ENV, str(fd))

    take_supervisor_fd()
    assert supervisor_fd() == fd
    assert os.environ.get(SUPERVISOR_FD_ENV) is None

    take_supervisor_fd()
    assert supervisor_fd() == fd


def test_windows_keeps_python_public_bind() -> None:
    bootstrap = BootstrapConfig(bind_host="0.0.0.0", daemon_port=20000, websocket_port=20001)
    with patch("gobby.runner_backend.os", SimpleNamespace(name="nt", environ={})):
        assert backend_bind(bootstrap) == BackendBind("0.0.0.0", 20000, 20001)


@pytest.mark.parametrize("supervised", [False, True])
def test_native_backend_uses_private_loopback_ports(
    monkeypatch: pytest.MonkeyPatch, supervised: bool
) -> None:
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", None)
    if supervised:
        monkeypatch.setattr("gobby.runner_backend._supervisor_fd", 123)
    bootstrap = BootstrapConfig(
        bind_host="0.0.0.0",
        daemon_port=20000,
        websocket_port=20001,
        front_door=FrontDoorConfig(enabled=False),
    )
    assert backend_bind(bootstrap) == (
        BackendBind("127.0.0.1", 20100, 20101)
        if supervised
        else BackendBind("0.0.0.0", 20000, 20001)
    )


@pytest.mark.parametrize("os_name", ["nt", "posix"])
@pytest.mark.parametrize(
    ("bind_host", "classified"),
    [
        ("[::1]", "::1"),
        ("[127.0.0.1", "127.0.0.1"),
        ("127.0.0.1]", "127.0.0.1"),
        ("\x1c127.0.0.1\x1f", "127.0.0.1"),
        (" localhost ", "localhost"),
        ("127.0.0.1", "127.0.0.1"),
    ],
)
def test_direct_backend_binds_the_loopback_host_it_classified(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    os_name: str,
    bind_host: str,
    classified: str,
) -> None:
    """A loopback host read from bootstrap.yaml is bound as the text that was classified.

    `is_loopback_host` (src/gobby/config/bootstrap.py:298-306) strips whitespace and either
    bracket first. Binding the raw text would let a resolver answer for another name.
    The plain `127.0.0.1` rows pass without that; changing a plain address turns them red.
    """
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", None)
    monkeypatch.setattr("gobby.runner_backend.os", SimpleNamespace(name=os_name, environ={}))
    bootstrap = bootstrap_from_mapping(
        {
            "files_home": str(tmp_path),
            "bind_host": bind_host,
            "daemon_port": 20000,
            "websocket_port": 20001,
            # Windows ignores an enabled front door; elsewhere only a disabled one binds directly.
            "front_door": {"enabled": os_name == "nt"},
        }
    )
    assert is_loopback_host(bind_host)
    assert backend_bind(bootstrap) == BackendBind(classified, 20000, 20001)


@pytest.mark.skipif(os.name != "posix", reason="Unix pipe readiness contract")
async def test_supervisor_eof_writes_stop_and_requests_drain(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    read_fd, write_fd = os.pipe()
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", read_fd)
    drained = asyncio.Event()
    with patch("gobby.runner_backend.write_shutdown_intent") as marker:
        task = asyncio.create_task(watch_supervisor(drained.set))
        try:
            await asyncio.sleep(0)
            os.write(write_fd, b"alive")
            await asyncio.sleep(0)
            assert not drained.is_set()
            os.close(write_fd)
            write_fd = -1
            await asyncio.wait_for(task, timeout=2)
            assert drained.is_set()
            marker.assert_called_once_with("supervisor_liveness_eof", ShutdownIntent.STOP)
            with pytest.raises(OSError):
                os.fstat(read_fd)
        finally:
            if write_fd != -1:
                os.close(write_fd)
            if not task.done():
                task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await task


@pytest.mark.skipif(os.name != "posix", reason="Unix pipe readiness contract")
async def test_supervisor_eof_requests_drain_when_the_stop_marker_fails(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """A marker the writer cannot write (it logs the failure) still ends in the drain."""
    read_fd, write_fd = os.pipe()
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", read_fd)
    drained = asyncio.Event()
    with patch("gobby.runner_backend.write_shutdown_intent", side_effect=OSError("disk full")):
        task = asyncio.create_task(watch_supervisor(drained.set))
        os.close(write_fd)
        with contextlib.suppress(OSError):
            await asyncio.wait_for(task, timeout=2)
    assert drained.is_set(), "a failed EOF marker skipped the worker's drain"
    assert task.exception() is None, "the EOF watch failed after the drain request"
    with pytest.raises(OSError):
        os.fstat(read_fd)


@pytest.mark.parametrize(
    ("latched", "configured", "refused"),
    [
        (None, {"terminal_ws": "native"}, False),
        ("proxy", {}, False),
        ("native", {"terminal_ws": "native"}, False),
        ("compare", {"terminal_ws": "compare"}, False),
        ("proxy", {"terminal_ws": "native"}, True),
        ("native", {}, True),
        ("native", {"terminal_ws": "compare"}, True),
    ],
)
def test_terminal_route_flip_requires_a_gdaemon_restart(
    monkeypatch: pytest.MonkeyPatch,
    latched: str | None,
    configured: dict[str, FrontDoorRouteBackend],
    refused: bool,
) -> None:
    monkeypatch.delenv("GOBBY_TERMINAL_ROUTE", raising=False)
    if latched is not None:
        monkeypatch.setenv("GOBBY_TERMINAL_ROUTE", latched)
    bootstrap = BootstrapConfig(front_door=FrontDoorConfig(routes=configured))
    if refused:
        with pytest.raises(StartRefusal, match="restart gdaemon"):
            require_latched_terminal_route(bootstrap)
    else:
        require_latched_terminal_route(bootstrap)


@pytest.mark.skipif(os.name != "posix", reason="Unix pipe readiness contract")
async def test_write_token_travels_only_over_the_supervisor_pipe(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", None)
    await watch_supervisor(lambda: None)
    assert supervisor_write_token() is None

    read_fd, write_fd = os.pipe()
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", read_fd)
    drained = asyncio.Event()
    with patch("gobby.runner_backend.write_shutdown_intent"):
        task = asyncio.create_task(watch_supervisor(drained.set))
        try:
            await asyncio.sleep(0)
            os.write(write_fd, b"start-")
            await asyncio.sleep(0)
            assert supervisor_write_token() is None
            os.write(write_fd, b"token\n")
            await asyncio.sleep(0)
            assert supervisor_write_token() == "start-token"
            assert not any("start-token" in value for value in os.environ.values())
            assert not any("start-token" in arg for arg in sys.argv)
            assert not drained.is_set()
            os.close(write_fd)
            write_fd = -1
            await asyncio.wait_for(task, timeout=2)
            assert drained.is_set()
            assert supervisor_write_token() is None
        finally:
            if write_fd != -1:
                os.close(write_fd)
            if not task.done():
                task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await task


@pytest.mark.skipif(os.name != "posix", reason="Unix pipe cancellation contract")
async def test_watcher_cancellation_closes_pipe_without_shutdown(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    read_fd, write_fd = os.pipe()
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", read_fd)
    drained = asyncio.Event()
    with patch("gobby.runner_backend.write_shutdown_intent") as marker:
        task = asyncio.create_task(watch_supervisor(drained.set))
        try:
            await asyncio.sleep(0)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            assert not drained.is_set()
            marker.assert_not_called()
            with pytest.raises(OSError):
                os.fstat(read_fd)
        finally:
            os.close(write_fd)
