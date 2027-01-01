"""Tests for the worker channel: the marked-start boot, the framed reply and the golden replay.

A marked start reads one inherited credential descriptor and one channel descriptor, both
named by environment variables that only the Rust supervisor sets. The golden replay checks
the handshake vectors shared with the Rust client.
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import os
import socket
import struct
import subprocess
import sys
from collections.abc import Callable, Coroutine
from pathlib import Path
from types import SimpleNamespace
from typing import cast
from unittest.mock import patch

import pytest
from fastapi import FastAPI

import gobby
from gobby.agents.constants import GOBBY_AGENT_API_TOKEN, IDENTITY_ENV_VARS
from gobby.config.bootstrap import BootstrapConfigError, load_bootstrap
from gobby.providers.version_gate import AGY_UNPUBLISHED_REASON, peek_agy_support
from gobby.runner import main, run_gobby
from gobby.runner_backend import supervisor_write_token
from gobby.runner_init import StartRefusal
from gobby.runtime_grants.lease_view import RuntimeLeaseView
from gobby.servers._app_lifecycle import create_lifespan
from gobby.servers.http import HTTPServer
from gobby.storage.hub import write_fence
from gobby.storage.hub.write_fence import EPOCH_ENV
from gobby.storage.schema_contract import expected_schema_identity
from gobby.worker.channel import (
    WORKER_CHANNEL_FD_ENV,
    WORKER_CREDENTIAL_FD_ENV,
    WORKER_MARKER_ENV,
    WorkerBoot,
    serve_worker,
    take_worker_boot,
)
from gobby.worker.protocol import ACCEPTED_PROTOCOL_VERSIONS

pytestmark = pytest.mark.unit

CREDENTIAL = "channel-test-credential"
SECRET = "never-echoed-credential"
GOLDEN_PATH = Path(__file__).resolve().parents[1] / "contracts" / "worker_handshake.json"
SCHEMA_IDENTITY_PLACEHOLDER = json.dumps("$schema_identity")
MIN_WIRE_INTEGER = -(2**63)
MAX_WIRE_INTEGER = 2**64 - 1
REPLY_TIMEOUT_SECONDS = 10.0
FRAME = struct.Struct(">I")
BOOT_VARIABLES = (WORKER_MARKER_ENV, WORKER_CHANNEL_FD_ENV, WORKER_CREDENTIAL_FD_ENV, EPOCH_ENV)
LAUNCH_EPOCH = 41
# Far above the lowest free descriptor, so no descriptor opened during the test reuses it.
UNUSED_DESCRIPTOR = 1023
# Far above the C int range that os.fstat and os.fdopen accept.
OUT_OF_C_INT_DESCRIPTOR = 1 << 60
# A marked start on win32 is refused before any descriptor is read.
UNIX_MARKED_START = pytest.mark.skipif(
    sys.platform == "win32", reason="a marked start needs the worker channel, which is unix-only"
)


def _credential_descriptor(payload: bytes) -> int:
    """Return the read end of a pipe holding payload, with its write end already closed."""
    read_fd, write_fd = os.pipe()
    os.write(write_fd, payload)
    os.close(write_fd)
    return read_fd


def _close_quietly(fd: int) -> None:
    """Close a descriptor that the code under test may already have closed."""
    with contextlib.suppress(OSError):
        os.close(fd)


@UNIX_MARKED_START
def test_take_worker_boot_pops_marker_and_reads_credential(monkeypatch: pytest.MonkeyPatch) -> None:
    credential_fd = _credential_descriptor(CREDENTIAL.encode("utf-8"))
    channel_socket, peer = socket.socketpair()
    try:
        monkeypatch.setenv(WORKER_MARKER_ENV, "1")
        monkeypatch.setenv(WORKER_CHANNEL_FD_ENV, str(channel_socket.fileno()))
        monkeypatch.setenv(WORKER_CREDENTIAL_FD_ENV, str(credential_fd))
        monkeypatch.setenv(EPOCH_ENV, str(LAUNCH_EPOCH))
        boot = take_worker_boot()
        assert boot == WorkerBoot(
            channel_fd=channel_socket.fileno(), fencing_epoch=LAUNCH_EPOCH, credential=CREDENTIAL
        )
        assert not any(name in os.environ for name in BOOT_VARIABLES)
        with pytest.raises(OSError):
            os.fstat(credential_fd)
    finally:
        _close_quietly(credential_fd)
        channel_socket.close()
        peer.close()


@UNIX_MARKED_START
@pytest.mark.parametrize("epoch", [None, "", "seven", "-1", " 41", str(2**63)])
def test_take_worker_boot_refuses_a_marker_without_a_valid_launch_epoch(
    monkeypatch: pytest.MonkeyPatch, epoch: str | None
) -> None:
    """A marked worker that cannot name the lease epoch it was spawned under never starts."""
    credential_fd = _credential_descriptor(CREDENTIAL.encode("utf-8"))
    channel_socket, peer = socket.socketpair()
    try:
        monkeypatch.setenv(WORKER_MARKER_ENV, "1")
        monkeypatch.setenv(WORKER_CHANNEL_FD_ENV, str(channel_socket.fileno()))
        monkeypatch.setenv(WORKER_CREDENTIAL_FD_ENV, str(credential_fd))
        if epoch is None:
            monkeypatch.delenv(EPOCH_ENV, raising=False)
        else:
            monkeypatch.setenv(EPOCH_ENV, epoch)
        with pytest.raises(StartRefusal) as refused:
            take_worker_boot()
        assert EPOCH_ENV in str(refused.value)
        assert EPOCH_ENV not in os.environ
        assert write_fence.armed_epoch() is None
    finally:
        _close_quietly(credential_fd)
        channel_socket.close()
        peer.close()


@UNIX_MARKED_START
def test_a_marked_start_reads_its_boot_without_loading_the_runner(tmp_path: Path) -> None:
    """gdaemon's handshake deadline runs while the worker imports, so its boot stays light."""
    code = (
        "import sys\n"
        "from gobby.runner import main\n"
        "try:\n"
        "    main()\n"
        "except SystemExit as exc:\n"
        "    print(exc.code, 'gobby.runner_init' in sys.modules)\n"
    )
    env = {name: value for name, value in os.environ.items() if name not in BOOT_VARIABLES}
    env |= {
        "PYTHONPATH": str(Path(gobby.__file__).resolve().parents[1]),
        "GOBBY_HOME": str(tmp_path),
        WORKER_MARKER_ENV: "1",
    }

    done = subprocess.run(
        [sys.executable, "-c", code], env=env, capture_output=True, text=True, check=True
    )

    assert WORKER_CHANNEL_FD_ENV in done.stderr
    assert done.stdout.split() == ["78", "False"]


def test_an_unmarked_start_drops_a_stray_launch_epoch(monkeypatch: pytest.MonkeyPatch) -> None:
    for name in BOOT_VARIABLES:
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv(EPOCH_ENV, str(LAUNCH_EPOCH))

    assert take_worker_boot() is None
    assert EPOCH_ENV not in os.environ
    assert write_fence.armed_epoch() is None


@UNIX_MARKED_START
@pytest.mark.parametrize("channel_value", [None, "three"], ids=["missing", "not-an-integer"])
def test_take_worker_boot_refuses_a_marker_without_descriptors(
    monkeypatch: pytest.MonkeyPatch, channel_value: str | None
) -> None:
    credential_fd = _credential_descriptor(b"")
    try:
        monkeypatch.setenv(WORKER_MARKER_ENV, "1")
        monkeypatch.setenv(WORKER_CREDENTIAL_FD_ENV, str(credential_fd))
        if channel_value is None:
            monkeypatch.delenv(WORKER_CHANNEL_FD_ENV, raising=False)
        else:
            monkeypatch.setenv(WORKER_CHANNEL_FD_ENV, channel_value)
        with pytest.raises(StartRefusal) as refused:
            take_worker_boot()
        assert WORKER_CHANNEL_FD_ENV in str(refused.value)
    finally:
        _close_quietly(credential_fd)


@UNIX_MARKED_START
@pytest.mark.parametrize("variable", [WORKER_CHANNEL_FD_ENV, WORKER_CREDENTIAL_FD_ENV])
def test_take_worker_boot_refuses_a_descriptor_beyond_the_c_int_range(
    monkeypatch: pytest.MonkeyPatch, variable: str
) -> None:
    """A descriptor number no C int can hold is refused like any other invalid descriptor.

    The value reaches the descriptor calls only after the parser accepts it, and those calls
    raise OverflowError (os.fstat) or TypeError (os.fdopen) rather than OSError for it, so the
    parser itself must bound it.
    """
    credential_fd = _credential_descriptor(CREDENTIAL.encode("utf-8"))
    channel_socket, peer = socket.socketpair()
    valid = {
        WORKER_CHANNEL_FD_ENV: str(channel_socket.fileno()),
        WORKER_CREDENTIAL_FD_ENV: str(credential_fd),
    }
    try:
        monkeypatch.setenv(WORKER_MARKER_ENV, "1")
        for name, value in valid.items():
            monkeypatch.setenv(name, str(OUT_OF_C_INT_DESCRIPTOR) if name == variable else value)
        try:
            take_worker_boot()
        except (StartRefusal, OverflowError, TypeError) as exc:
            raised: BaseException | None = exc
        else:
            raised = None
        assert isinstance(raised, StartRefusal), (
            f"{variable}={OUT_OF_C_INT_DESCRIPTOR} raised {type(raised).__name__}, not a refusal"
        )
        assert variable in str(raised)
    finally:
        _close_quietly(credential_fd)
        channel_socket.close()
        peer.close()


def _serve_only(
    config_path: Path | None = None, verbose: bool = False, worker: WorkerBoot | None = None
) -> Coroutine[None, None, None]:
    """Stand in for run_gobby: a marked start goes straight to serving its channel."""
    assert worker is not None, "a marked start reached run_gobby without its worker boot"
    return serve_worker(worker, config_path=config_path, verbose=verbose)


@UNIX_MARKED_START
@pytest.mark.parametrize("channel_kind", ["closed", "not-a-socket"])
def test_marked_start_refuses_an_unusable_channel_descriptor_with_exit_78(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str], channel_kind: str
) -> None:
    """A channel number above stderr that is closed or is not a socket is a configuration refusal.

    The contract (docs/contracts/worker-protocol.md) requires the channel variable to name an
    inherited descriptor, and a refused marked start exits with status 78.
    """
    for name in (*IDENTITY_ENV_VARS, GOBBY_AGENT_API_TOKEN):
        monkeypatch.delenv(name, raising=False)
    credential_fd = _credential_descriptor(CREDENTIAL.encode("utf-8"))
    pipe_read, pipe_write = os.pipe()
    channel_fd = UNUSED_DESCRIPTOR if channel_kind == "closed" else pipe_read
    try:
        if channel_kind == "closed":
            with pytest.raises(OSError):
                os.fstat(channel_fd)
        monkeypatch.setenv(WORKER_MARKER_ENV, "1")
        monkeypatch.setenv(WORKER_CHANNEL_FD_ENV, str(channel_fd))
        monkeypatch.setenv(WORKER_CREDENTIAL_FD_ENV, str(credential_fd))
        with (
            patch("gobby.utils.spawn.seal_inherited_descriptors"),
            patch("gobby.utils.dev.worktree_daemon_refusal", return_value=None),
            patch("gobby.runner.run_gobby", new=_serve_only),
        ):
            try:
                main()
            except SystemExit as exc:
                exit_code = exc.code
            else:
                exit_code = None
        assert exit_code == 78, f"a {channel_kind} channel descriptor exited with {exit_code}"
        assert WORKER_CHANNEL_FD_ENV in capsys.readouterr().err
    finally:
        _close_quietly(credential_fd)
        _close_quietly(pipe_read)
        _close_quietly(pipe_write)


def test_take_worker_boot_refuses_windows(monkeypatch: pytest.MonkeyPatch) -> None:
    credential_fd = _credential_descriptor(b"")
    channel_socket, peer = socket.socketpair()
    try:
        monkeypatch.setenv(WORKER_MARKER_ENV, "1")
        monkeypatch.setenv(WORKER_CHANNEL_FD_ENV, str(channel_socket.fileno()))
        monkeypatch.setenv(WORKER_CREDENTIAL_FD_ENV, str(credential_fd))
        monkeypatch.setattr(os, "name", "nt")
        with pytest.raises(StartRefusal):
            take_worker_boot()
    finally:
        _close_quietly(credential_fd)
        channel_socket.close()
        peer.close()


def test_take_worker_boot_absent_marker_returns_none(monkeypatch: pytest.MonkeyPatch) -> None:
    for name in BOOT_VARIABLES:
        monkeypatch.delenv(name, raising=False)
    assert take_worker_boot() is None


def test_worker_boot_repr_omits_credential() -> None:
    boot = WorkerBoot(channel_fd=3, fencing_epoch=LAUNCH_EPOCH, credential=SECRET)
    assert SECRET not in repr(boot)


def _frame(payload: bytes) -> bytes:
    return FRAME.pack(len(payload)) + payload


def _handshake_request(credential: str) -> bytes:
    envelope = {
        "protocol_version": 1,
        "generation": 7,
        "operation_id": "7:1",
        "command": "handshake",
        "body": {"credential": credential},
    }
    return json.dumps(envelope, separators=(",", ":")).encode("utf-8")


async def _send_and_read_reply(
    reader: asyncio.StreamReader, writer: asyncio.StreamWriter, request: bytes
) -> bytes | None:
    """Send one request frame and return the reply frame, or None if the channel closes first."""
    try:
        async with asyncio.timeout(REPLY_TIMEOUT_SECONDS):
            writer.write(_frame(request))
            await writer.drain()
            (size,) = FRAME.unpack(await reader.readexactly(FRAME.size))
            return await reader.readexactly(size)
    except (ConnectionError, asyncio.IncompleteReadError, TimeoutError):
        return None


async def test_serve_worker_answers_a_handshake_over_the_channel() -> None:
    parent, child = socket.socketpair()
    reader, writer = await asyncio.open_connection(sock=parent)
    serve = asyncio.create_task(
        serve_worker(
            WorkerBoot(channel_fd=child.detach(), fencing_epoch=LAUNCH_EPOCH, credential=CREDENTIAL)
        )
    )
    try:
        reply = await _send_and_read_reply(reader, writer, _handshake_request(CREDENTIAL))
    finally:
        writer.close()
        async with asyncio.timeout(REPLY_TIMEOUT_SECONDS):
            await serve
    assert reply is not None, "the channel closed before a reply frame arrived"
    envelope = json.loads(reply)
    assert envelope["result"]["protocol_version"] == 1


class _FactoryResultRan(RuntimeError):
    """Raised by the create a recording factory returns, so its reply names that create."""


def _initialize_request(phase: str) -> bytes:
    envelope = {
        "protocol_version": 1,
        "generation": 7,
        "operation_id": "7:2",
        "command": "initialize",
        "body": {"phase": phase},
    }
    return json.dumps(envelope, separators=(",", ":")).encode("utf-8")


async def test_serve_worker_builds_the_runner_factory(monkeypatch: pytest.MonkeyPatch) -> None:
    built: list[tuple[Path | None, bool]] = []

    async def recorded_create() -> object:
        raise _FactoryResultRan("the recorded factory's create ran")

    def recording_factory(
        config_path: Path | None, verbose: bool
    ) -> Callable[[], Coroutine[None, None, object]]:
        built.append((config_path, verbose))
        return recorded_create

    monkeypatch.setattr("gobby.worker.facade.runner_create_factory", recording_factory)
    parent, child = socket.socketpair()
    reader, writer = await asyncio.open_connection(sock=parent)
    serve = asyncio.create_task(
        serve_worker(
            WorkerBoot(channel_fd=child.detach(), fencing_epoch=LAUNCH_EPOCH, credential=CREDENTIAL)
        )
    )
    try:
        bound = await _send_and_read_reply(reader, writer, _handshake_request(CREDENTIAL))
        reply = await _send_and_read_reply(
            reader, writer, _initialize_request("storage_and_config")
        )
    finally:
        writer.close()
        async with asyncio.timeout(REPLY_TIMEOUT_SECONDS):
            await serve

    assert bound is not None and reply is not None, "the channel closed before a reply frame"
    assert built == [(None, False)]
    result = json.loads(reply)["result"]
    assert result["message"] == "the recorded factory's create ran"
    assert result["error_type"] == "_FactoryResultRan"


async def test_run_gobby_passes_config_path_and_verbose(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    served: list[tuple[WorkerBoot, Path | None, bool]] = []
    leases: list[RuntimeLeaseView | None] = []

    async def recording_serve(
        boot: WorkerBoot,
        *,
        config_path: Path | None = None,
        verbose: bool = False,
        lease: RuntimeLeaseView | None = None,
    ) -> None:
        served.append((boot, config_path, verbose))
        leases.append(lease)

    # The worker binds a view of gdaemon's lease before serving; no database is read here.
    monkeypatch.setattr(RuntimeLeaseView, "bind", lambda _self: None)

    # run_gobby reads this temporary bootstrap before its worker branch, never the real one.
    config_path = tmp_path / "bootstrap.yaml"
    config_path.write_text(
        f"database_url: postgresql://localhost/gobby\nfiles_home: {tmp_path / 'files'}\n",
        encoding="utf-8",
    )
    config_path.chmod(0o600)
    monkeypatch.setattr("gobby.worker.channel.serve_worker", recording_serve)
    boot = WorkerBoot(
        channel_fd=UNUSED_DESCRIPTOR, fencing_epoch=LAUNCH_EPOCH, credential=CREDENTIAL
    )

    await run_gobby(config_path=config_path, verbose=True, worker=boot)

    assert served == [(boot, config_path, True)]
    assert len(leases) == 1 and isinstance(leases[0], RuntimeLeaseView)
    assert leases[0].database_url == "postgresql://localhost/gobby"
    # The launch epoch arms the fence and is the one epoch the lease view may bind.
    assert write_fence.armed_epoch() == LAUNCH_EPOCH
    assert leases[0].expected_epoch == LAUNCH_EPOCH


async def _token_once_it_is(expected: str | None) -> str | None:
    """The token when it becomes ``expected``, or whatever it still is at the bound."""
    with contextlib.suppress(TimeoutError):
        async with asyncio.timeout(REPLY_TIMEOUT_SECONDS):
            while supervisor_write_token() != expected:
                await asyncio.sleep(0.01)
    return supervisor_write_token()


@UNIX_MARKED_START
@pytest.mark.parametrize("gdaemon_dies", [False, True], ids=["worker-ends", "pipe-eof"])
async def test_a_marked_start_holds_the_pipe_token_and_never_writes_a_stop_marker(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, gdaemon_dies: bool
) -> None:
    """The native WS bind needs gdaemon's token; the channel's end, not the pipe's, stops a worker."""
    monkeypatch.setattr("gobby.utils.local_token._daemon_bootstrap", None)
    monkeypatch.setattr(RuntimeLeaseView, "bind", lambda _self: None)
    config_path = tmp_path / "bootstrap.yaml"
    config_path.write_text(
        f"database_url: postgresql://localhost/gobby\nfiles_home: {tmp_path / 'files'}\n",
        encoding="utf-8",
    )
    config_path.chmod(0o600)
    read_fd, write_fd = os.pipe()
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", read_fd)
    tokens: list[str | None] = []

    async def serve(_boot: WorkerBoot, **_kwargs: object) -> None:
        nonlocal write_fd
        os.write(write_fd, b"start-token\n")
        tokens.append(await _token_once_it_is("start-token"))
        if gdaemon_dies:
            os.close(write_fd)
            write_fd = -1
            tokens.append(await _token_once_it_is(None))

    monkeypatch.setattr("gobby.worker.channel.serve_worker", serve)
    try:
        with patch("gobby.runner_backend.write_shutdown_intent") as marker:
            await run_gobby(
                config_path=config_path,
                worker=WorkerBoot(
                    channel_fd=UNUSED_DESCRIPTOR, fencing_epoch=LAUNCH_EPOCH, credential=CREDENTIAL
                ),
            )
    finally:
        if write_fd != -1:
            os.close(write_fd)

    assert tokens == (["start-token", None] if gdaemon_dies else ["start-token"])
    marker.assert_not_called()
    # The reader ends with the worker: no token is held and the pipe is closed.
    assert supervisor_write_token() is None
    with pytest.raises(OSError):
        os.fstat(read_fd)


async def test_a_marked_start_provisions_break_glass_before_serving(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """A home served only by workers still gets its loopback recovery credential."""
    monkeypatch.setattr("gobby.utils.local_token._daemon_bootstrap", None)
    monkeypatch.setattr(RuntimeLeaseView, "bind", lambda _self: None)
    config_path = tmp_path / "bootstrap.yaml"
    config_path.write_text(
        f"database_url: postgresql://localhost/gobby\nfiles_home: {tmp_path / 'files'}\n",
        encoding="utf-8",
    )
    config_path.chmod(0o600)
    credential = tmp_path / "break_glass"
    present_at_serve: list[bool] = []

    async def recording_serve(
        boot: WorkerBoot,
        *,
        config_path: Path | None = None,
        verbose: bool = False,
        lease: RuntimeLeaseView | None = None,
    ) -> None:
        present_at_serve.append(credential.is_file())

    monkeypatch.setattr("gobby.worker.channel.serve_worker", recording_serve)

    await run_gobby(
        config_path=config_path,
        worker=WorkerBoot(
            channel_fd=UNUSED_DESCRIPTOR, fencing_epoch=LAUNCH_EPOCH, credential=CREDENTIAL
        ),
    )

    assert present_at_serve == [True]
    assert credential.stat().st_mode & 0o077 == 0


@UNIX_MARKED_START
@pytest.mark.parametrize("selection", ["native", "legacy", "default"])
async def test_worker_bootstrap_selection(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, selection: str
) -> None:
    home = tmp_path / "state"
    config_dir = tmp_path / "config"
    home.mkdir()
    config_dir.mkdir()
    monkeypatch.setenv("GOBBY_HOME", str(home))
    monkeypatch.delenv("GOBBY_BOOTSTRAP_PATH", raising=False)
    monkeypatch.setattr("gobby.utils.local_token._daemon_bootstrap", None)
    monkeypatch.setattr(RuntimeLeaseView, "bind", lambda _self: None)

    selected = config_dir / "alternate.yaml"
    for path, database in (
        (selected, "selected"),
        (config_dir / "bootstrap.yaml", "sibling"),
        (home / "bootstrap.yaml", "default"),
    ):
        path.write_text(
            f"database_url: postgresql://localhost/{database}\nfiles_home: {tmp_path / 'files'}\n",
            encoding="utf-8",
        )
        path.chmod(0o600)

    if selection == "native":
        monkeypatch.setenv("GOBBY_BOOTSTRAP_PATH", str(selected))
    calls: list[tuple[str, str | None, bool, bool]] = []

    async def record_worker(
        _boot: WorkerBoot,
        *,
        config_path: Path | None = None,
        verbose: bool = False,
        lease: RuntimeLeaseView | None = None,
    ) -> None:
        assert lease is not None
        calls.append(
            (
                lease.database_url,
                load_bootstrap(str(config_path) if config_path else None).database_url,
                (home / "break_glass").is_file(),
                (config_dir / "break_glass").is_file(),
            )
        )

    monkeypatch.setattr("gobby.worker.channel.serve_worker", record_worker)
    await run_gobby(
        config_path=None if selection == "default" else selected,
        worker=WorkerBoot(
            channel_fd=UNUSED_DESCRIPTOR, fencing_epoch=LAUNCH_EPOCH, credential=CREDENTIAL
        ),
    )

    expected_database, state_home, config_home = {
        "native": ("selected", True, False),
        "legacy": ("sibling", False, True),
        "default": ("default", True, False),
    }[selection]
    url = f"postgresql://localhost/{expected_database}"
    assert calls == [(url, url, state_home, config_home)]


@UNIX_MARKED_START
@pytest.mark.parametrize("unsafe", ["mode", "symlink"])
async def test_worker_refuses_unsafe_selected_bootstrap(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, unsafe: str
) -> None:
    monkeypatch.setenv("GOBBY_HOME", str(tmp_path))
    monkeypatch.setattr(RuntimeLeaseView, "bind", lambda _self: None)

    async def stub_worker(_boot: WorkerBoot, **_kwargs: object) -> None:
        pass

    monkeypatch.setattr("gobby.worker.channel.serve_worker", stub_worker)
    canonical = tmp_path / "bootstrap.yaml"
    canonical.write_text(
        f"database_url: postgresql://localhost/gobby\nfiles_home: {tmp_path / 'files'}\n",
        encoding="utf-8",
    )
    canonical.chmod(0o600)
    selected = tmp_path / "alternate.yaml"
    if unsafe == "mode":
        selected.write_bytes(canonical.read_bytes())
        selected.chmod(0o644)
    else:
        selected.symlink_to(canonical)
    monkeypatch.setenv("GOBBY_BOOTSTRAP_PATH", str(selected))

    with pytest.raises(BootstrapConfigError, match="permissions|cannot (read|open)"):
        await run_gobby(
            config_path=selected,
            worker=WorkerBoot(
                channel_fd=UNUSED_DESCRIPTOR, fencing_epoch=LAUNCH_EPOCH, credential=CREDENTIAL
            ),
        )


async def test_a_marked_start_passes_the_http_version_gate_outside_test_mode(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """The worker's HTTP startup refuses to run until the version probe has published."""

    class PastTheGate(Exception):
        """Raised by the first lifespan step after the gate, which ends the startup there."""

    def past_the_gate() -> None:
        raise PastTheGate

    server = SimpleNamespace(port=0, test_mode=False, resolve_runtime_config=past_the_gate)
    lifespan = create_lifespan(
        cast(HTTPServer, server),
        None,
        hook_manager_factory_getter=lambda: SimpleNamespace,
        codex_adapter_cls_getter=lambda: SimpleNamespace,
    )
    outcomes: list[str] = []

    async def serve_http(_boot: WorkerBoot, **_kwargs: object) -> None:
        try:
            async with lifespan(FastAPI()):
                outcomes.append("started")
        except (PastTheGate, RuntimeError) as exc:
            outcomes.append(str(exc) or type(exc).__name__)

    monkeypatch.setattr(RuntimeLeaseView, "bind", lambda _self: None)
    monkeypatch.setattr("gobby.worker.channel.serve_worker", serve_http)
    config_path = tmp_path / "bootstrap.yaml"
    config_path.write_text(
        f"database_url: postgresql://localhost/gobby\nfiles_home: {tmp_path / 'files'}\n",
        encoding="utf-8",
    )
    config_path.chmod(0o600)

    await run_gobby(
        config_path=config_path,
        worker=WorkerBoot(
            channel_fd=UNUSED_DESCRIPTOR, fencing_epoch=LAUNCH_EPOCH, credential=CREDENTIAL
        ),
    )

    assert outcomes == ["PastTheGate"]
    # No agy is installed in these tests, and an absent one still publishes a record.
    record = peek_agy_support()
    assert record.supported is False
    assert record.installed_version is None
    assert record.reason != AGY_UNPUBLISHED_REASON


def _recording_integers(values: list[int]) -> Callable[[str], int]:
    """A json parse_int hook that records every integer literal it reads."""

    def parse(text: str) -> int:
        value = int(text)
        values.append(value)
        return value

    return parse


def test_golden_vectors_replay_python() -> None:
    golden = json.loads(GOLDEN_PATH.read_text(encoding="utf-8"))
    assert golden["schema"] == "worker-handshake-golden"
    assert golden["versions"] == list(ACCEPTED_PROTOCOL_VERSIONS)
    identity = expected_schema_identity()
    identity_text = json.dumps(identity, sort_keys=True)
    for case in golden["cases"]:
        name = case["name"]
        text = json.dumps(case["reply"]).replace(SCHEMA_IDENTITY_PLACEHOLDER, identity_text)
        integers: list[int] = []
        reply = json.loads(text, parse_int=_recording_integers(integers))
        result = reply["result"]
        out_of_range = [
            value for value in integers if not MIN_WIRE_INTEGER <= value <= MAX_WIRE_INTEGER
        ]
        if case["expect"] == "unknown_outcome":
            assert out_of_range, name
        elif case["expect"] == "identity_mismatch":
            assert case["command"] == "handshake", name
            assert result["schema_identity"] != identity, name
        else:
            assert case["expect"] == "accepted", name
            assert not out_of_range, name
            if case["command"] == "handshake":
                assert result["schema_identity"] == identity, name
