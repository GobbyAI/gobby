"""Regression tests for exclusive daemon PID-file ownership."""

from __future__ import annotations

import hashlib
import json
import logging
import os
import select
import stat
import subprocess  # nosec B404 - the test's child is started through gobby.utils.spawn
import sys
import threading
from contextlib import ExitStack
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

import psutil
import pytest
from click.testing import CliRunner

import gobby.runner_lifecycle as runner_lifecycle
from gobby.cli._daemon_services import ServiceStartResult
from gobby.cli.daemon_lifecycle import _do_stop
from gobby.cli.daemon_singleton import admit_direct_start
from gobby.cli.daemon_start import start
from gobby.cli.runtime import CliRuntime
from gobby.cli.utils_process import _is_process_alive
from gobby.config.logging import LoggingSettings
from gobby.runner import GobbyRunner, main, run_gobby
from gobby.runner_pid_file import (
    FailOpenPidOwnership,
    ProbeState,
    SingletonFsyncError,
    SingletonOpenError,
    SingletonProbe,
    SingletonRecordError,
    SingletonReservationError,
    _pid_is_alive,
    adopt_inherited_claim,
    cancel_service_reservation,
    claim_pid_file,
    convert_or_acquire_service_claim,
    probe_daemon_lock,
    reserve_service_start,
    service_nonce_path,
)
from gobby.runner_pid_record import decode_record, encode_record, next_generation
from gobby.utils import spawn
from gobby.worker.channel import WorkerBoot
from tests.runner_helpers import create_base_patches

pytestmark = [pytest.mark.unit, pytest.mark.usefixtures("fast_stop_hook_grace_window")]


@pytest.fixture(autouse=True)
def _isolate_daemon_bootstrap(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr("gobby.utils.local_token._daemon_bootstrap", None)
    # main() consumes the launch environment; run_gobby() uses captured module state.
    monkeypatch.delenv("GOBBY_SUPERVISOR_FD", raising=False)
    monkeypatch.setattr("gobby.runner_backend._supervisor_fd", None)


@pytest.fixture
def contention_bootstrap(tmp_path: Path) -> Path:
    bootstrap_path = tmp_path / "bootstrap.yaml"
    files_home = tmp_path / "files"
    files_home.mkdir()
    bootstrap_path.write_text(
        "database_url: postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test\n"
        f"files_home: {files_home}\n",
        encoding="utf-8",
    )
    bootstrap_path.chmod(0o600)
    return bootstrap_path


def _daemon_probe(pid: int = 4242) -> SingletonProbe:
    return SingletonProbe(state=ProbeState.DAEMON, pid=pid, role="daemon")


def _rust_pid_claim_peer() -> Path:
    root = Path(__file__).resolve().parents[1]
    target = Path(os.environ.get("CARGO_TARGET_DIR", str(root / "target")))
    if not target.is_absolute():
        target = root / target
    return target / "debug/examples/pid_claim_fixture"


@pytest.mark.skipif(os.name != "posix", reason="Rust flock capability is Unix-only")
@pytest.mark.parametrize("role", ["daemon", "maintenance"])
def test_probe_reports_gdaemon_claim(tmp_path: Path, role: str) -> None:
    """Build peer first: cargo build -p gobby-daemon --example pid_claim_fixture."""
    peer = _rust_pid_claim_peer()
    assert peer.is_file(), "build the Rust pid_claim_fixture example before this focused test"
    pid_file = tmp_path / "gobby.pid"
    env = dict(os.environ)
    env.pop("GOBBY_SERVICE_LAUNCH", None)
    env.pop("GOBBY_SERVICE_NONCE", None)
    child = spawn.popen(
        [str(peer), str(pid_file), role],
        env=env,
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        assert child.stdout is not None
        ready, _, _ = select.select([child.stdout], [], [], 10)
        assert ready, "Rust peer did not publish its claim"
        banner = child.stdout.readline().split()
        assert banner[0] == "ready"
        probe = probe_daemon_lock(pid_file)
        assert probe.state is (ProbeState.DAEMON if role == "daemon" else ProbeState.MAINTENANCE)
        assert probe.pid == int(banner[1])
        assert probe.role == role
        assert probe.generation == 1
        winner = pid_file.with_name("gobby.pid.lock").read_bytes()
        assert claim_pid_file(pid_file) is None
        assert pid_file.with_name("gobby.pid.lock").read_bytes() == winner
        output, errors = child.communicate("release\n", timeout=10)
        assert child.returncode == 0, (output, errors)
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT
        claim = claim_pid_file(pid_file)
        assert claim is not None
        claim.release()
    finally:
        if child.poll() is None:
            child.kill()
        child.communicate(timeout=10)


@pytest.mark.parametrize(
    ("status", "expected"),
    [(psutil.STATUS_RUNNING, True), (psutil.STATUS_ZOMBIE, False)],
)
def test_pid_liveness_distinguishes_exited_owners(status: str, expected: bool) -> None:
    with patch("gobby.runner_pid_file.psutil.Process") as process:
        process.return_value.status.return_value = status
        assert _pid_is_alive(12345) is expected


@pytest.mark.parametrize(
    ("error", "expected"),
    [(psutil.NoSuchProcess(12345), False), (psutil.AccessDenied(12345), True)],
)
def test_pid_liveness_preserves_permission_safety(error: psutil.Error, expected: bool) -> None:
    with patch("gobby.runner_pid_file.psutil.Process", side_effect=error):
        assert _pid_is_alive(12345) is expected


@pytest.mark.parametrize("pid", [0, -1])
def test_pid_liveness_rejects_invalid_owner(pid: int) -> None:
    assert not _pid_is_alive(pid)


@pytest.mark.skipif(os.name != "posix", reason="Rust flock capability is Unix-only")
def test_restart_claim_accepts_unreaped_native_owner(tmp_path: Path) -> None:
    """Restart must reclaim after owner exit, before its external parent reaps it."""
    peer = _rust_pid_claim_peer()
    assert peer.is_file(), "build the Rust pid_claim_fixture example before this focused test"
    pid_file = tmp_path / "gobby.pid"
    env = dict(os.environ)
    env.pop("GOBBY_SERVICE_LAUNCH", None)
    env.pop("GOBBY_SERVICE_NONCE", None)
    child = spawn.popen(
        [str(peer), str(pid_file), "daemon"],
        env=env,
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        assert child.stdout is not None
        ready, _, _ = select.select([child.stdout], [], [], 10)
        assert ready, "Rust peer did not publish its claim"
        assert child.stdout.readline().split()[0] == "ready"
        assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
        assert child.stdin is not None
        child.stdin.write("release\n")
        child.stdin.flush()
        ready, _, _ = select.select([child.stdout], [], [], 10)
        assert ready, "Rust owner did not exit"
        assert child.stdout.read() == ""
        exited = os.waitid(os.P_PID, child.pid, os.WEXITED | os.WNOWAIT)
        assert exited is not None
        assert exited.si_status == 0
        assert psutil.Process(child.pid).status() == psutil.STATUS_ZOMBIE

        # Do not poll/wait/communicate until the successor has claimed ownership.
        assert pid_file.read_text().strip() == str(child.pid)
        os.kill(child.pid, 0)
        assert not _is_process_alive(child.pid)
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT
        claim, error = admit_direct_start(pid_file)
        assert claim is not None, error
        try:
            assert error is None
            assert pid_file.read_text().strip() == str(os.getpid())
            assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
        finally:
            claim.release()
    finally:
        if child.poll() is None:
            child.kill()
        output, errors = child.communicate(timeout=10)
        assert child.returncode == 0, (output, errors)


@pytest.mark.parametrize("name", ["daemon_claim", "service_reservation"])
def test_pid_record_goldens_are_python_canonical(name: str) -> None:
    path = Path(__file__).parent / "fixtures/pid_file_records" / f"{name}.json"
    raw = path.read_bytes().rstrip(b"\n")
    record = decode_record(raw)
    assert record is not None
    assert encode_record(record) == raw
    assert record["generation"] == (7 if name == "daemon_claim" else 8)


@pytest.mark.skipif(os.name != "posix", reason="Rust flock capability is Unix-only")
@pytest.mark.parametrize("marker", ["1", "0", "true"])
def test_gdaemon_converts_python_reservation(tmp_path: Path, marker: str) -> None:
    peer = _rust_pid_claim_peer()
    assert peer.is_file(), "build the Rust pid_claim_fixture example before this focused test"
    pid_file = tmp_path / "雪-😀.pid"
    reserved = reserve_service_start(pid_file, backend="launchd")
    env = {**os.environ, "GOBBY_SERVICE_LAUNCH": marker, "GOBBY_SERVICE_NONCE": reserved.nonce_path}
    child = spawn.popen(
        [str(peer), str(pid_file)],
        env=env,
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        if marker != "1":
            output, errors = child.communicate(timeout=10)
            assert child.returncode != 0, output
            assert "claim refused" in errors
            assert probe_daemon_lock(pid_file).state is ProbeState.LIVE_RESERVATION
            assert Path(reserved.nonce_path).read_text() == reserved.nonce
            return
        assert child.stdout is not None
        ready, _, _ = select.select([child.stdout], [], [], 10)
        assert ready, "Rust peer did not convert its reservation"
        assert child.stdout.readline().startswith("ready ")
        probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.DAEMON
        assert probe.pid == child.pid
        assert probe.generation == 2
        assert not Path(reserved.nonce_path).exists()
        record = decode_record(pid_file.with_name(f"{pid_file.name}.lock").read_bytes())
        assert record is not None
        assert record["ack"] == {"status": "converted", "pid": child.pid}
        output, errors = child.communicate("release\n", timeout=10)
        assert child.returncode == 0, (output, errors)
    finally:
        if child.poll() is None:
            child.kill()
        child.communicate(timeout=10)
        cancel_service_reservation(pid_file)


@pytest.mark.skipif(os.name != "posix", reason="Rust flock capability is Unix-only")
@pytest.mark.parametrize(
    "generation,expected",
    [
        pytest.param("١", 1, id="unicode-digit"),
        pytest.param("+1", 1, id="plus"),
        pytest.param("1_0", 1, id="underscore"),
        pytest.param(" 1", 1, id="whitespace"),
        pytest.param("", 1, id="empty"),
        pytest.param("01", 1, id="leading-zero"),
        pytest.param("-0", 1, id="negative-zero"),
        pytest.param(-1, 1, id="negative-integer"),
        pytest.param("-1", 1, id="negative-string"),
        pytest.param(True, 1, id="true"),
        pytest.param(False, 1, id="false"),
        pytest.param(3.0, 1, id="float"),
        pytest.param(None, 1, id="null"),
        pytest.param([1], 1, id="array"),
        pytest.param(0, 1, id="zero"),
        pytest.param("0", 1, id="zero-string"),
        pytest.param(1, 2, id="positive"),
        pytest.param("10", 11, id="positive-string"),
        pytest.param(2**63 - 1, 2**63, id="i64-max"),
        pytest.param(2**63, 2**63 + 1, id="above-i64"),
        pytest.param(str(2**63), 2**63 + 1, id="above-i64-string"),
        pytest.param(10**100, 10**100 + 1, id="unbounded-integer"),
        pytest.param(str(10**100), 10**100 + 1, id="unbounded-string"),
    ],
)
def test_generation_contract_matches_gdaemon(
    tmp_path: Path, generation: object, expected: int
) -> None:
    """Canonical nonnegative decimal generations agree through actual claims."""
    assert next_generation({"generation": generation}) == expected
    peer = _rust_pid_claim_peer()
    assert peer.is_file(), "build the Rust pid_claim_fixture example first"
    pid_file = tmp_path / "gobby.pid"
    lock = pid_file.with_name("gobby.pid.lock")
    lock.write_bytes(
        encode_record(
            {"version": 1, "state": "maintenance", "role": "maintenance", "generation": generation}
        )
    )
    child = spawn.popen(
        [str(peer), str(pid_file), "maintenance"],
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        output, errors = child.communicate("release\n", timeout=10)
        assert child.returncode == 0, (output, errors)
        assert output.startswith("ready ")
        result = decode_record(lock.read_bytes())
        assert result is not None
        assert result["generation"] == expected
    finally:
        if child.poll() is None:
            child.kill()
        child.communicate(timeout=10)


def test_canonical_generation_string_has_unbounded_magnitude() -> None:
    result = next_generation({"generation": "1" + "0" * 5000})
    assert result == 10**5000 + 1, "canonical generation lost magnitude at the runtime digit cap"


@pytest.mark.skipif(os.name != "posix", reason="Rust flock capability is Unix-only")
@pytest.mark.parametrize("string_generation", [False, True], ids=["integer", "string"])
def test_digit_cap_generation_roundtrip_matches_gdaemon(
    tmp_path: Path, string_generation: bool
) -> None:
    """Both readers increment a 5000-digit prior through a full decimal carry."""
    digit_limit = sys.get_int_max_str_digits()
    digits = "9" * 5000
    token = json.dumps(digits) if string_generation else digits
    body = '{"generation":' + token + ',"role":"maintenance","state":"maintenance","version":1}'
    checksum = hashlib.sha256(body.encode()).hexdigest()
    raw = ('{"checksum":"' + checksum + '",' + body[1:]).encode()
    prior = decode_record(raw)
    assert prior is not None
    assert encode_record(prior) == raw
    expected = 10**5000
    assert next_generation(prior) == expected
    python_record = {**prior, "generation": expected}
    python_raw = encode_record(python_record)
    decoded = decode_record(python_raw)
    assert decoded is not None
    assert decoded["generation"] == expected
    assert b'"generation":1' + b"0" * 5000 + b"," in python_raw

    peer = _rust_pid_claim_peer()
    assert peer.is_file(), "build the Rust pid_claim_fixture example first"
    pid_file = tmp_path / "gobby.pid"
    lock = pid_file.with_name("gobby.pid.lock")
    lock.write_bytes(raw)
    child = spawn.popen(
        [str(peer), str(pid_file), "maintenance"],
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    try:
        output, errors = child.communicate("release\n", timeout=10)
        assert child.returncode == 0, (output, errors)
        assert output.startswith("ready ")
        rust_raw = lock.read_bytes()
        rust_record = decode_record(rust_raw)
        assert rust_record is not None
        assert rust_record["generation"] == expected
        assert encode_record(rust_record) == rust_raw
        assert sys.get_int_max_str_digits() == digit_limit
    finally:
        if child.poll() is None:
            child.kill()
        child.communicate(timeout=10)


@pytest.mark.skipif(os.name != "posix", reason="Rust fixture peer is Unix-only")
@pytest.mark.parametrize("name", ["daemon_claim", "service_reservation"])
def test_gdaemon_reads_pid_record_without_mutation(tmp_path: Path, name: str) -> None:
    raw = (Path(__file__).parent / "fixtures" / "pid_file_records" / f"{name}.json").read_bytes()
    expected = decode_record(raw)
    assert expected is not None
    path = tmp_path / "gobby.pid.lock"
    path.write_bytes(raw)
    result = spawn.run(
        [str(_rust_pid_claim_peer()), str(path), "read-record"],
        input="",
        capture_output=True,
        text=True,
        timeout=10,
    )
    assert result.returncode == 0, result.stderr
    assert result.stdout.strip() == f"pid {expected['pid']} generation {expected['generation']}"
    assert path.read_bytes() == raw
    assert list(tmp_path.iterdir()) == [path]


def _cli_runtime() -> CliRunner:
    return CliRunner()


def test_claim_pid_file_refuses_to_overwrite_live_pid(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"
    pid_file.write_text("4242")

    with patch("gobby.runner_pid_file._pid_is_alive", return_value=True):
        claim = claim_pid_file(pid_file)

    assert claim is None
    assert pid_file.read_text() == "4242"


def test_second_pid_claim_preserves_winners_record(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"
    winner = claim_pid_file(pid_file)

    assert winner is not None
    try:
        loser = claim_pid_file(pid_file)
        assert loser is None
        assert pid_file.read_text() == str(os.getpid())
    finally:
        winner.release()


def test_claim_records_owner_pid_in_lock_file(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"
    claim = claim_pid_file(pid_file)

    assert claim is not None
    try:
        record = json.loads((tmp_path / "gobby.pid.lock").read_text())
        assert record["pid"] == os.getpid()
        assert record["role"] == "daemon"
    finally:
        claim.release()


def test_probe_daemon_lock_returns_absent_when_free(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"

    assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT

    claim = claim_pid_file(pid_file)
    assert claim is not None
    claim.release()
    assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT


def test_probe_daemon_lock_reads_held_lock_without_write_access(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"
    claim = claim_pid_file(pid_file)
    assert claim is not None
    real_open = os.open

    def deny_writable_open(path: str | os.PathLike[str], flags: int, *args: int) -> int:
        if flags & (os.O_WRONLY | os.O_RDWR):
            raise PermissionError(f"sandbox denies writing {path}")
        return real_open(path, flags, *args)

    with patch("gobby.runner_pid_file.os.open", side_effect=deny_writable_open):
        try:
            probe = probe_daemon_lock(pid_file)
            assert probe.state is ProbeState.DAEMON
            assert probe.pid == os.getpid()
        finally:
            claim.release()
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT


def test_probe_daemon_lock_reports_owner_while_held(tmp_path: Path) -> None:
    pid_file = tmp_path / "gobby.pid"
    claim = claim_pid_file(pid_file)

    assert claim is not None
    try:
        probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.DAEMON
        assert probe.pid == os.getpid()
    finally:
        claim.release()


async def test_run_gobby_contention_returns_before_runner_construction(
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
    contention_bootstrap: Path,
) -> None:
    """A losing daemon returns before any mutable subsystem is constructed."""
    with (
        patch("gobby.cli.utils.get_gobby_home", return_value=tmp_path),
        patch("gobby.runner_pid_file.claim_pid_file", return_value=None),
        patch("gobby.runner_pid_file.probe_daemon_lock", return_value=_daemon_probe()),
        patch("gobby.runner.GobbyRunner") as runner_cls,
        patch(
            "gobby.providers.version_gate.probe_and_publish_agy_support",
            new_callable=AsyncMock,
        ) as probe,
        caplog.at_level(logging.INFO, logger="gobby.runner"),
    ):
        await run_gobby(config_path=contention_bootstrap)

    runner_cls.assert_not_called()
    probe.assert_not_called()
    assert "4242" in caplog.text
    assert "exiting cleanly" in caplog.text


def test_main_preserves_native_pid_claim(tmp_path: Path) -> None:
    """Backend entry leaves its native owner's singleton and PID untouched."""
    pid_file = tmp_path / "gobby.pid"
    claim = claim_pid_file(pid_file)
    assert claim is not None
    original = pid_file.read_bytes()
    worker_boot = WorkerBoot(channel_fd=3, fencing_epoch=1, credential="test-worker")
    observed: list[tuple[Path | None, bool, WorkerBoot | None]] = []

    async def record_start(
        config_path: Path | None = None, verbose: bool = False, worker: WorkerBoot | None = None
    ) -> None:
        observed.append((config_path, verbose, worker))

    try:
        with (
            patch("gobby.worker.channel.take_worker_boot", return_value=worker_boot),
            patch("gobby.runner.run_gobby", new=record_start),
        ):
            main()
        assert observed == [(None, False, worker_boot)]
        assert pid_file.read_bytes() == original
        assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
        assert claim_pid_file(pid_file) is None
    finally:
        claim.release()
    assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT


@pytest.mark.asyncio
async def test_serve_failure_cleans_up_and_exits_zero_when_winner_is_healthy(
    mock_config: MagicMock,
    tmp_path: Path,
    caplog: pytest.LogCaptureFixture,
) -> None:
    patches = create_base_patches(mock_config=mock_config)
    pid_file = tmp_path / "gobby.pid"
    cleanup_pid_file = MagicMock(side_effect=lambda: pid_file.unlink(missing_ok=True))
    shutdown = AsyncMock()

    async def run_cleanup(*_args: object, **kwargs: object) -> None:
        cleanup = kwargs["cleanup_pid_file"]
        assert callable(cleanup)
        cleanup()

    shutdown.side_effect = run_cleanup
    with ExitStack() as stack:
        [stack.enter_context(item) for item in patches]
        stack.enter_context(patch("gobby.cli.utils.get_gobby_home", return_value=tmp_path))
        stack.enter_context(patch("gobby.runner_maintenance.cleanup_pid_file", cleanup_pid_file))
        stack.enter_context(patch("gobby.runner_maintenance.setup_signal_handlers"))
        stack.enter_context(patch.object(runner_lifecycle, "_init_subsystems", AsyncMock()))
        stack.enter_context(patch.object(runner_lifecycle, "_start_periodic_tasks"))
        stack.enter_context(patch.object(runner_lifecycle, "shutdown_daemon_services", shutdown))
        stack.enter_context(patch("gobby.runner._healthy_daemon_running", return_value=True))
        stack.enter_context(patch("uvicorn.Config"))
        server_class = stack.enter_context(patch("uvicorn.Server"))
        stack.enter_context(
            patch(
                "gobby.servers.uvicorn_shutdown.install_uvicorn_shutdown_filter",
                return_value=MagicMock(),
            )
        )
        stack.enter_context(patch("gobby.servers.uvicorn_shutdown.remove_uvicorn_shutdown_filter"))

        server = SimpleNamespace(started=False, serve=AsyncMock(side_effect=SystemExit(1)))
        server_class.return_value = server
        runner = GobbyRunner()

        with caplog.at_level(logging.ERROR, logger="gobby.runner_lifecycle"):
            await runner.run(ownership_resolution=FailOpenPidOwnership("test"))

    shutdown.assert_awaited_once()
    cleanup_pid_file.assert_called_once()
    assert runner._shutdown_requested is True
    assert "HTTP server failed before binding (SystemExit(1))" in caplog.text
    assert "requesting daemon shutdown" in caplog.text
    assert not pid_file.exists()


def test_ownership_parameters_have_no_default() -> None:
    """Plan 1.4.19-1.4.21 witness: ownership must be resolved before construction,
    so neither entry point may offer a defaulted ownership parameter."""
    import inspect

    from gobby.runner import GobbyRunner
    from gobby.runner_lifecycle import run_daemon

    run_param = inspect.signature(GobbyRunner.run).parameters["ownership_resolution"]
    daemon_param = inspect.signature(run_daemon).parameters["ownership_resolution"]
    assert run_param.default is inspect.Parameter.empty
    assert daemon_param.default is inspect.Parameter.empty
    assert run_param.kind is inspect.Parameter.KEYWORD_ONLY
    assert daemon_param.kind is inspect.Parameter.KEYWORD_ONLY


class TestRoleBearingClaim:
    def test_default_role_is_daemon(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        claim = claim_pid_file(pid_file)
        assert claim is not None
        try:
            assert claim.role == "daemon"
            probe = probe_daemon_lock(pid_file)
            assert probe.state is ProbeState.DAEMON
            assert probe.role == "daemon"
        finally:
            claim.release()

    def test_maintenance_claim_is_not_daemon(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        claim = claim_pid_file(pid_file, role="maintenance")
        assert claim is not None
        try:
            assert claim.role == "maintenance"
            probe = probe_daemon_lock(pid_file)
            assert probe.state is ProbeState.MAINTENANCE
            assert probe.pid == os.getpid()
            assert probe.is_live_daemon() is False
        finally:
            claim.release()

    def test_daemon_and_maintenance_are_exclusive(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        winner = claim_pid_file(pid_file, role="maintenance")
        assert winner is not None
        try:
            assert claim_pid_file(pid_file, role="daemon") is None
            assert claim_pid_file(pid_file, role="maintenance") is None
        finally:
            winner.release()


class TestServiceReservation:
    def test_reserve_writes_owner_only_nonce_and_live_probe(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        nonce = Path(reservation.nonce_path)
        assert nonce.is_file()
        assert stat.S_IMODE(nonce.stat().st_mode) == 0o600
        probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.LIVE_RESERVATION
        assert probe.reservation is not None
        assert probe.reservation.backend == "launchd"
        assert claim_pid_file(pid_file, role="maintenance") is None
        assert claim_pid_file(pid_file, role="daemon") is None

    def test_convert_matching_nonce_becomes_daemon(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="systemd")
        with patch.dict(
            os.environ,
            {
                "GOBBY_SERVICE_LAUNCH": "1",
                "GOBBY_SERVICE_NONCE": reservation.nonce_path,
            },
            clear=False,
        ):
            claim = convert_or_acquire_service_claim(pid_file)
        assert claim.role == "daemon"
        try:
            probe = probe_daemon_lock(pid_file)
            assert probe.state is ProbeState.DAEMON
            assert not Path(reservation.nonce_path).exists()
        finally:
            claim.release()

    def test_mismatched_nonce_refuses_and_leaves_reservation(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="windows")
        other = tmp_path / "other.nonce"
        other.write_text("not-the-nonce", encoding="utf-8")
        with (
            patch.dict(
                os.environ,
                {"GOBBY_SERVICE_LAUNCH": "1", "GOBBY_SERVICE_NONCE": str(other)},
                clear=False,
            ),
            pytest.raises(SingletonReservationError),
        ):
            convert_or_acquire_service_claim(pid_file)
        probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.LIVE_RESERVATION
        assert Path(reservation.nonce_path).is_file()

    def test_missing_nonce_with_live_reservation_refuses(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        Path(reservation.nonce_path).unlink()
        with (
            patch.dict(
                os.environ,
                {
                    "GOBBY_SERVICE_LAUNCH": "1",
                    "GOBBY_SERVICE_NONCE": reservation.nonce_path,
                },
                clear=False,
            ),
            pytest.raises(SingletonReservationError),
        ):
            convert_or_acquire_service_claim(pid_file)
        assert probe_daemon_lock(pid_file).state is ProbeState.LIVE_RESERVATION

    def test_replay_consumed_nonce_fails(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        env = {
            "GOBBY_SERVICE_LAUNCH": "1",
            "GOBBY_SERVICE_NONCE": reservation.nonce_path,
        }
        with patch.dict(os.environ, env, clear=False):
            claim = convert_or_acquire_service_claim(pid_file)
        claim.release()
        Path(reservation.nonce_path).write_text(reservation.nonce, encoding="utf-8")
        with patch.dict(os.environ, env, clear=False), pytest.raises(SingletonReservationError):
            convert_or_acquire_service_claim(pid_file)
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT

    def test_marked_runner_without_reservation_direct_acquires(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        missing = service_nonce_path(pid_file)
        with patch.dict(
            os.environ,
            {"GOBBY_SERVICE_LAUNCH": "1", "GOBBY_SERVICE_NONCE": str(missing)},
            clear=False,
        ):
            claim = convert_or_acquire_service_claim(pid_file)
        assert claim.role == "daemon"
        try:
            assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
            assert not missing.exists()
        finally:
            claim.release()

    def test_unmarked_runner_does_not_take_service_branch(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        with patch.dict(os.environ, {"GOBBY_SERVICE_NONCE": reservation.nonce_path}, clear=False):
            os.environ.pop("GOBBY_SERVICE_LAUNCH", None)
            assert claim_pid_file(pid_file) is None
        assert probe_daemon_lock(pid_file).state is ProbeState.LIVE_RESERVATION
        assert Path(reservation.nonce_path).is_file()

    def test_expired_reservation_is_cleared_before_admission(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        with patch("gobby.runner_pid_record.time.time", return_value=reservation.issued_at + 31):
            claim = claim_pid_file(pid_file, role="maintenance")
        assert claim is not None
        try:
            assert probe_daemon_lock(pid_file).state is ProbeState.MAINTENANCE
            assert not Path(reservation.nonce_path).exists()
        finally:
            claim.release()

    def test_previous_boot_reservation_is_cleared(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="systemd")
        with patch("gobby.runner_pid_record.current_boot_id", return_value="other-boot"):
            claim = claim_pid_file(pid_file, role="daemon")
        assert claim is not None
        try:
            assert not Path(reservation.nonce_path).exists()
        finally:
            claim.release()

    def test_cleanup_does_not_delete_unrelated_nonce(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        stranger = tmp_path / "stranger.nonce"
        stranger.write_text("keep-me", encoding="utf-8")
        with patch("gobby.runner_pid_record.time.time", return_value=reservation.issued_at + 31):
            claim = claim_pid_file(pid_file)
        assert claim is not None
        claim.release()
        assert stranger.read_text(encoding="utf-8") == "keep-me"
        assert not Path(reservation.nonce_path).exists()

    def test_tampered_nonce_refuses_consume_and_keeps_file(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        Path(reservation.nonce_path).write_text("tampered", encoding="utf-8")
        with (
            patch.dict(
                os.environ,
                {
                    "GOBBY_SERVICE_LAUNCH": "1",
                    "GOBBY_SERVICE_NONCE": reservation.nonce_path,
                },
                clear=False,
            ),
            pytest.raises(SingletonReservationError),
        ):
            convert_or_acquire_service_claim(pid_file)
        assert Path(reservation.nonce_path).read_text(encoding="utf-8") == "tampered"
        assert probe_daemon_lock(pid_file).state is ProbeState.LIVE_RESERVATION

    def test_fresh_nonce_succeeds_after_parent_crash_cleanup(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        first = reserve_service_start(pid_file, backend="launchd")
        with patch("gobby.runner_pid_record.time.time", return_value=first.issued_at + 31):
            second = reserve_service_start(pid_file, backend="launchd")
        assert second.nonce != first.nonce
        assert Path(second.nonce_path).is_file()
        assert probe_daemon_lock(pid_file).state is ProbeState.LIVE_RESERVATION

    def test_second_reserve_refuses_while_live(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reserve_service_start(pid_file, backend="launchd")
        with pytest.raises(SingletonReservationError):
            reserve_service_start(pid_file, backend="launchd")

    def test_second_reserve_refuses_when_issuer_pid_is_dead(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        with patch("gobby.runner_pid_file.os.getpid", return_value=999_999):
            reserve_service_start(pid_file, backend="launchd")
        with (
            patch("gobby.runner_pid_file._pid_is_alive", return_value=False),
            pytest.raises(SingletonReservationError),
        ):
            reserve_service_start(pid_file, backend="launchd")

    def test_convert_succeeds_when_issuer_exits_before_claim(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        with patch("gobby.runner_pid_file.os.getpid", return_value=999_999):
            reservation = reserve_service_start(pid_file, backend="systemd")
        with (
            patch("gobby.runner_pid_file._pid_is_alive", return_value=False),
            patch.dict(
                os.environ,
                {
                    "GOBBY_SERVICE_LAUNCH": "1",
                    "GOBBY_SERVICE_NONCE": reservation.nonce_path,
                },
                clear=False,
            ),
        ):
            claim = convert_or_acquire_service_claim(pid_file)
        assert claim.role == "daemon"
        try:
            assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
        finally:
            claim.release()

    def test_probe_reports_stale_reservation_without_clearing(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="windows")
        with patch("gobby.runner_pid_record.time.time", return_value=reservation.issued_at + 31):
            probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.STALE_RESERVATION
        assert Path(reservation.nonce_path).is_file()


class TestTransitioningAndFailures:
    def test_torn_record_is_transitioning(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        lock_path = pid_file.with_name(f"{pid_file.name}.lock")
        lock_path.write_text("{not-json", encoding="utf-8")
        probe = probe_daemon_lock(pid_file)
        assert probe.state is ProbeState.TRANSITIONING

    def test_probe_reports_transitioning_while_lock_held_before_publish(
        self, tmp_path: Path
    ) -> None:
        from gobby.runner_pid_file import _lock_file, _unlock_file
        from gobby.runner_pid_record import write_transitioning_record

        pid_file = tmp_path / "gobby.pid"
        lock_path = pid_file.with_name(f"{pid_file.name}.lock")
        lock_fd = os.open(lock_path, os.O_RDWR | os.O_CREAT, 0o600)
        started = threading.Event()
        release = threading.Event()

        def holder() -> None:
            _lock_file(lock_fd)
            write_transitioning_record(lock_fd, generation=1)
            started.set()
            release.wait(timeout=5)
            _unlock_file(lock_fd)

        thread = threading.Thread(target=holder)
        thread.start()
        assert started.wait(timeout=5)
        try:
            assert probe_daemon_lock(pid_file).state is ProbeState.TRANSITIONING
        finally:
            release.set()
            thread.join(timeout=5)
            os.close(lock_fd)

    def test_open_failure_raises_typed_error(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        with (
            patch("gobby.runner_pid_file.os.open", side_effect=OSError("denied")),
            pytest.raises(SingletonOpenError),
        ):
            claim_pid_file(pid_file)

    def test_fsync_failure_raises_and_releases(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        with (
            patch("gobby.runner_pid_record.os.fsync", side_effect=OSError("disk")),
            pytest.raises((SingletonFsyncError, SingletonRecordError)),
        ):
            claim_pid_file(pid_file)
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT

    async def test_run_gobby_does_not_convert_lock_failure_to_fail_open(
        self, tmp_path: Path, contention_bootstrap: Path
    ) -> None:
        with (
            patch("gobby.cli.utils.get_gobby_home", return_value=tmp_path),
            patch(
                "gobby.runner_pid_file.claim_pid_file",
                side_effect=SingletonOpenError("denied"),
            ),
            patch("gobby.runner.GobbyRunner") as runner_cls,
            pytest.raises(SingletonOpenError),
        ):
            await run_gobby(config_path=contention_bootstrap)
        runner_cls.assert_not_called()


class TestInheritedClaim:
    def test_adopt_inherited_fd_does_not_open_second_claim(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        parent = claim_pid_file(pid_file)
        assert parent is not None
        env = parent.inherit_environment()
        adopted = adopt_inherited_claim(pid_file, env=env)
        assert adopted is not None
        try:
            assert claim_pid_file(pid_file) is None
            assert probe_daemon_lock(pid_file).state is ProbeState.DAEMON
        finally:
            adopted.release()

    def test_spawned_child_does_not_hold_the_adopted_lock(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        parent = claim_pid_file(pid_file)
        assert parent is not None
        # gobby start hands the lock over through pass_fds, which leaves it inheritable.
        os.set_inheritable(parent.fileno(), True)
        adopted = adopt_inherited_claim(pid_file, env=parent.inherit_environment())
        assert adopted is not None
        child = spawn.popen(
            [sys.executable, "-c", "import sys; sys.stdin.read()"], stdin=subprocess.PIPE
        )
        try:
            # A crash closes the lock without unlocking it; the child is still running.
            adopted.detach()
            successor = claim_pid_file(pid_file)
            assert successor is not None
            successor.release()
        finally:
            child.communicate(b"")


class TestStartStopBarriers:
    @pytest.fixture(autouse=True)
    def activation_preflight(self, monkeypatch: pytest.MonkeyPatch) -> None:
        # These tests exercise singleton barriers after activation preflight.
        monkeypatch.setattr(
            "gobby.releases.activation.agent_activation_refusal", lambda _operation: None
        )
        monkeypatch.setattr(
            "gobby.storage.schema_divergence.binary_set_apply_refusal", lambda *_args: None
        )

    def test_start_refuses_maintenance_before_services(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        claim = claim_pid_file(pid_file, role="maintenance")
        assert claim is not None
        services = MagicMock()
        runtime = MagicMock()
        try:
            with (
                patch("gobby.cli.daemon_start.get_gobby_home", return_value=tmp_path),
                patch("gobby.cli.daemon_start._start_dependency_errors", return_value=[]),
                patch("gobby.cli.daemon_start._services_start", services),
                patch("gobby.cli.runtime.get_cli_runtime", runtime),
                patch(
                    "gobby.cli.daemon_start.get_service_status", return_value={"installed": False}
                ),
            ):
                result = _cli_runtime().invoke(start, [])
        finally:
            claim.release()
        assert result.exit_code == 1
        assert "maintenance" in result.output.lower()
        services.assert_not_called()
        runtime.assert_not_called()

    def test_start_refuses_live_reservation_before_services(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reserve_service_start(pid_file, backend="launchd")
        services = MagicMock()
        with (
            patch("gobby.cli.daemon_start.get_gobby_home", return_value=tmp_path),
            patch("gobby.cli.daemon_start._start_dependency_errors", return_value=[]),
            patch("gobby.cli.daemon_start._services_start", services),
            patch("gobby.cli.runtime.get_cli_runtime") as runtime,
        ):
            result = _cli_runtime().invoke(start, [])
        assert result.exit_code == 1
        assert "reservation" in result.output.lower()
        services.assert_not_called()
        runtime.assert_not_called()

    def test_direct_start_transfers_native_reservation(self, tmp_path: Path) -> None:
        services = MagicMock(return_value=ServiceStartResult("skipped", "no compose"))
        process = MagicMock(pid=4242, poll=MagicMock(return_value=None))
        config = MagicMock()
        config.daemon_port = 60888
        config.websocket.port = 60889
        config.bind_host = "127.0.0.1"
        config.logging = LoggingSettings(dir=str(tmp_path / "logs"))
        config.ui.enabled = False
        # Both sandbox flags gate the real SRT preflight in `gobby start` (#21034).
        config.agent_sandbox.enabled = False
        config.web_chat_sandbox.enabled = False
        runtime = CliRuntime(config_file=None, config=config)
        with (
            patch("gobby.cli.daemon_start.get_gobby_home", return_value=tmp_path),
            patch("gobby.cli.daemon_start._start_dependency_errors", return_value=[]),
            patch("gobby.cli.daemon_start._services_start", services),
            patch("gobby.cli.runtime.get_cli_runtime", return_value=runtime),
            patch("gobby.cli.daemon_start.get_service_status", return_value={"installed": False}),
            patch("gobby.cli.daemon_start.init_local_storage", return_value=MagicMock()),
            patch("gobby.cli.daemon_start.is_port_available", return_value=True),
            # The binary-set probe and boot-id lookup shell out; neither may see the fake Popen.
            patch("gobby.storage.schema_divergence.binary_set_apply_refusal", return_value=None),
            patch("gobby.runner_pid_record.current_boot_id", return_value="boot-test"),
            patch("gobby.runner_pid_file.current_boot_id", return_value="boot-test"),
            patch("gobby.cli.daemon_start.subprocess.Popen", return_value=process) as popen,
            patch("gobby.cli.daemon_start._wait_for_daemon_health", return_value=0.1),
            patch("gobby.cli.daemon_start._poll_startup_progress", return_value=True),
            patch("gobby.cli.daemon_start._reconcile_exposures"),
            patch("gobby.cli.daemon_start.has_auth_env", return_value=True),
            patch("gobby.cli.daemon_lifecycle.time.sleep"),
        ):
            (tmp_path / "logs").mkdir()
            result = _cli_runtime().invoke(start, [])
        assert result.exit_code == 0
        assert (tmp_path / "logs" / "runtime.log").is_file()
        kwargs = popen.call_args.kwargs
        assert "GOBBY_SINGLETON_LOCK_FD" not in kwargs["env"]
        assert kwargs["env"]["GOBBY_SERVICE_LAUNCH"] == "1"
        assert kwargs["env"]["GOBBY_SERVICE_NONCE"]
        assert kwargs["env"]["GOBBY_BACKEND_COMMAND"]
        assert not kwargs.get("pass_fds")

    def test_do_stop_refuses_maintenance_before_runtime(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        claim = claim_pid_file(pid_file, role="maintenance")
        assert claim is not None
        ctx = MagicMock()
        try:
            with (
                patch("gobby.cli.daemon_lifecycle.get_gobby_home", return_value=tmp_path),
                patch("gobby.cli.runtime.get_cli_runtime") as runtime,
                patch("gobby.cli.daemon_lifecycle.get_service_status") as svc,
                patch("gobby.cli.daemon_lifecycle.stop_daemon_util") as stop_util,
            ):
                ok = _do_stop(ctx, docker_flag=False)
        finally:
            claim.release()
        assert ok is False
        runtime.assert_not_called()
        svc.assert_not_called()
        stop_util.assert_not_called()

    def test_do_stop_cancels_live_reservation(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reservation = reserve_service_start(pid_file, backend="launchd")
        ctx = MagicMock()
        with (
            patch("gobby.cli.daemon_lifecycle.get_gobby_home", return_value=tmp_path),
            patch("gobby.cli.runtime.get_cli_runtime") as runtime,
            patch("gobby.cli.daemon_lifecycle.get_service_status") as svc,
            patch("gobby.cli.daemon_lifecycle.stop_daemon_util") as stop_util,
        ):
            ok = _do_stop(ctx, docker_flag=False)
        assert ok is True
        runtime.assert_not_called()
        svc.assert_not_called()
        stop_util.assert_not_called()
        assert probe_daemon_lock(pid_file).state is ProbeState.ABSENT
        assert not Path(reservation.nonce_path).exists()

    def test_cancel_reservation_is_idempotent_after_clear(self, tmp_path: Path) -> None:
        pid_file = tmp_path / "gobby.pid"
        reserve_service_start(pid_file, backend="systemd")
        first = cancel_service_reservation(pid_file)
        second = cancel_service_reservation(pid_file)
        assert first.state is ProbeState.ABSENT
        assert second.state is ProbeState.ABSENT


class TestRunGobbyMaintenanceContention:
    async def test_run_gobby_treats_maintenance_as_contention(
        self, tmp_path: Path, caplog: pytest.LogCaptureFixture, contention_bootstrap: Path
    ) -> None:
        probe = SingletonProbe(state=ProbeState.MAINTENANCE, pid=99, role="maintenance")
        with (
            patch("gobby.cli.utils.get_gobby_home", return_value=tmp_path),
            patch("gobby.runner_pid_file.claim_pid_file", return_value=None),
            patch("gobby.runner_pid_file.probe_daemon_lock", return_value=probe),
            patch("gobby.runner.GobbyRunner") as runner_cls,
            patch(
                "gobby.providers.version_gate.probe_and_publish_agy_support",
                new_callable=AsyncMock,
            ) as version_probe,
            caplog.at_level(logging.INFO, logger="gobby.runner"),
        ):
            await run_gobby(config_path=contention_bootstrap)
        runner_cls.assert_not_called()
        version_probe.assert_not_called()
        assert "maintenance" in caplog.text.lower()
        assert "live daemon" not in caplog.text.lower()
